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
use jsonrpsee::server::{BatchRequestConfig, Server, ServerConfig as JsonRpcServerConfig};
use tokio::{
    task::{JoinError, JoinHandle},
    time::Instant,
};
use tokio_util::sync::CancellationToken;
use tracing::{info, warn};

use crate::{ProverServiceServer, ServerConfig, StatusPoller};

/// Network, RPC body-limit, and poller settings for [`ProverService`].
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
}

impl ProverServiceConfig {
    /// Validates configuration invariants before binding listeners or connecting to the database.
    ///
    /// # Errors
    ///
    /// Returns an error if any RPC body limit is zero, `status_poller_interval_secs` is zero,
    /// `stuck_request_timeout_mins` is not positive, or any two non-zero listen addresses conflict.
    pub fn validate(&self) -> eyre::Result<()> {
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

        for (lhs_name, lhs, rhs_name, rhs) in [
            (
                "health_listen_addr",
                self.health_listen_addr,
                "requester_rpc_listen_addr",
                self.requester_rpc_listen_addr,
            ),
            (
                "health_listen_addr",
                self.health_listen_addr,
                "worker_rpc_listen_addr",
                self.worker_rpc_listen_addr,
            ),
            (
                "requester_rpc_listen_addr",
                self.requester_rpc_listen_addr,
                "worker_rpc_listen_addr",
                self.worker_rpc_listen_addr,
            ),
        ] {
            if Self::listen_addrs_conflict(lhs, rhs) {
                bail!("{lhs_name} ({lhs}) conflicts with {rhs_name} ({rhs})");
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
#[derive(Debug)]
pub struct ProverService;

impl ProverService {
    /// Phase-1 shutdown deadline for draining JSON-RPC servers and joining [`StatusPoller`].
    pub const SHUTDOWN_DRAIN_TIMEOUT: Duration = Duration::from_secs(15);

    /// Phase-2 shutdown deadline for stopping the health server and closing the database pool.
    ///
    /// Combined with [`Self::SHUTDOWN_DRAIN_TIMEOUT`] (20s total), this stays within Kubernetes's
    /// default 30s `terminationGracePeriodSeconds` when paired with a `preStop` delay under 10s
    /// (in general, `terminationGracePeriodSeconds` must exceed `preStop` + 20s).
    pub const SHUTDOWN_FINALIZE_TIMEOUT: Duration = Duration::from_secs(5);

    /// Runs the prover service lifecycle until `cancel` is triggered or a component exits.
    ///
    /// Startup order:
    /// 1. Bind and serve `/healthz` (200) and `/readyz` (503) immediately so liveness probes work
    ///    while database connectivity initializes.
    /// 2. Connect the Postgres pool while watching `cancel` and health-server exits.
    /// 3. Bind both JSON-RPC listeners before starting traffic or spawning [`StatusPoller`].
    /// 4. Flip `/readyz` to 200 and run until `cancel` or an unexpected component exit.
    /// 5. Flip `/readyz` to 503, stop both RPC servers and [`StatusPoller`] with a bounded drain,
    ///    then stop the health server and close the database pool.
    ///
    /// Calling `stop()` on the JSON-RPC servers closes their accept loops immediately while
    /// draining in-flight connections; deployments that need load balancers to deregister pods
    /// before listeners close should configure a Kubernetes `preStop` delay and ensure
    /// `terminationGracePeriodSeconds` exceeds `preStop` + 20s.
    pub async fn run(
        db_config: DatabaseConfig,
        server_config: ServerConfig,
        config: ProverServiceConfig,
        cancel: CancellationToken,
    ) -> eyre::Result<()> {
        let health_listen_addr = config.health_listen_addr;
        let max_proof_retries = server_config.max_proof_retries;
        let worker_queue = server_config.worker_queue;
        let poller_interval_secs = config.status_poller_interval_secs;
        let stuck_timeout_mins = config.stuck_request_timeout_mins;

        Self::run_lifecycle(
            server_config,
            config,
            cancel,
            move |ready, health_cancel| async move {
                let health_server = HealthServer::bind(health_listen_addr).await?;
                let health_addr = health_server.local_addr();
                info!(addr = %health_addr, "starting prover health HTTP server");
                Ok(tokio::spawn(health_server.serve(ready, health_cancel)))
            },
            async move {
                let pool = db_config
                    .init_pool()
                    .await
                    .map_err(|err| eyre!("failed to initialize database pool: {err:#}"))?;
                Ok(ProofRequestRepo::new(pool))
            },
            move |repo, poller_cancel| {
                let status_poller = StatusPoller::new(
                    repo,
                    poller_interval_secs,
                    stuck_timeout_mins,
                    max_proof_retries,
                    worker_queue,
                );
                tokio::spawn(async move { status_poller.run(poller_cancel).await })
            },
            |_, _| {},
        )
        .await
    }

    fn json_rpc_config(
        max_request_body_size: u32,
        max_response_body_size: u32,
    ) -> JsonRpcServerConfig {
        JsonRpcServerConfig::builder()
            .max_request_body_size(max_request_body_size)
            .max_response_body_size(max_response_body_size)
            .set_batch_request_config(BatchRequestConfig::Disabled)
            .build()
    }

    async fn bind_rpc_servers(config: &ProverServiceConfig) -> eyre::Result<(Server, Server)> {
        // SECURITY: This unauthenticated requester API is internal.
        // Deployments must restrict it to trusted clients on a private network.
        let requester_rpc_server = Server::builder()
            .set_config(Self::json_rpc_config(
                config.requester_max_request_body_bytes,
                config.requester_max_response_body_bytes,
            ))
            .build(config.requester_rpc_listen_addr)
            .await
            .wrap_err_with(|| {
                format!(
                    "failed to bind requester RPC server on {}",
                    config.requester_rpc_listen_addr
                )
            })?;

        // SECURITY: This unauthenticated worker API is internal.
        // Deployments must restrict it to trusted workers on a private network.
        let worker_rpc_server = Server::builder()
            .set_config(Self::json_rpc_config(
                config.worker_max_request_body_bytes,
                config.worker_max_response_body_bytes,
            ))
            .build(config.worker_rpc_listen_addr)
            .await
            .wrap_err_with(|| {
                format!("failed to bind worker RPC server on {}", config.worker_rpc_listen_addr)
            })?;

        Ok((requester_rpc_server, worker_rpc_server))
    }

    fn health_exit_error(res: Result<eyre::Result<()>, JoinError>) -> eyre::Result<()> {
        match res {
            Ok(Ok(())) => Err(eyre!("health HTTP server exited unexpectedly")),
            Ok(Err(err)) => Err(eyre!("health HTTP server failed: {err:#}")),
            Err(err) => Err(eyre!("health HTTP server task panicked: {err}")),
        }
    }

    async fn finalize_shutdown(
        health_cancel: &CancellationToken,
        health_handle: &mut JoinHandle<eyre::Result<()>>,
        health_done: &mut bool,
        repo: Option<&ProofRequestRepo>,
    ) {
        let finalize_deadline = Instant::now() + Self::SHUTDOWN_FINALIZE_TIMEOUT;
        health_cancel.cancel();
        let mut pool_done = repo.is_none();

        let health_drain = async {
            if !*health_done {
                match (&mut *health_handle).await {
                    Ok(Ok(())) => {}
                    Ok(Err(err)) => warn!(error = %err, "health HTTP server exited with error"),
                    Err(err) => warn!(error = %err, "health HTTP server task panicked"),
                }
                *health_done = true;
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
                health_server_done = *health_done,
                db_pool_closed = pool_done,
                "timed out shutting down health server and closing database pool"
            );
            if !*health_done {
                health_handle.abort();
                let _ = health_handle.await;
                *health_done = true;
            }
        }
    }

    async fn run_lifecycle<FHealth, HealthFut, InitFut, FPoller, FReady>(
        server_config: ServerConfig,
        config: ProverServiceConfig,
        cancel: CancellationToken,
        start_health: FHealth,
        init_repo: InitFut,
        spawn_poller: FPoller,
        on_ready: FReady,
    ) -> eyre::Result<()>
    where
        FHealth: FnOnce(Arc<AtomicBool>, CancellationToken) -> HealthFut,
        HealthFut: Future<Output = eyre::Result<JoinHandle<eyre::Result<()>>>>,
        InitFut: Future<Output = eyre::Result<ProofRequestRepo>>,
        FPoller: FnOnce(ProofRequestRepo, CancellationToken) -> JoinHandle<()>,
        FReady: FnOnce(SocketAddr, SocketAddr),
    {
        config.validate()?;
        server_config.validate()?;

        if cancel.is_cancelled() {
            info!("shutdown signal already received before startup; skipping initialization");
            return Ok(());
        }

        let ready = Arc::new(AtomicBool::new(false));
        let health_cancel = CancellationToken::new();
        let _health_guard = health_cancel.clone().drop_guard();
        let mut health_handle = start_health(Arc::clone(&ready), health_cancel.clone()).await?;
        let mut health_done = false;
        let mut repo_to_close: Option<ProofRequestRepo> = None;

        let run_result: eyre::Result<()> = async {
            let repo = tokio::select! {
                biased;
                () = cancel.cancelled() => {
                    info!("shutdown signal received before database connection initialized");
                    return Ok(());
                }
                res = &mut health_handle => {
                    health_done = true;
                    return Self::health_exit_error(res);
                }
                res = init_repo => res?,
            };
            repo_to_close = Some(repo.clone());

            if cancel.is_cancelled() {
                info!("shutdown signal received before binding RPC servers");
                return Ok(());
            }

            let (requester_rpc_server, worker_rpc_server) = Self::bind_rpc_servers(&config).await?;
            let requester_local_addr = requester_rpc_server
                .local_addr()
                .wrap_err("failed to read requester RPC server address")?;
            let worker_local_addr = worker_rpc_server
                .local_addr()
                .wrap_err("failed to read worker RPC server address")?;

            if cancel.is_cancelled() {
                info!("shutdown signal received before starting RPC servers");
                return Ok(());
            }

            let prover_server = ProverServiceServer::new(repo.clone(), server_config);
            info!(
                addr = %requester_local_addr,
                max_request_body_bytes = config.requester_max_request_body_bytes,
                max_response_body_bytes = config.requester_max_response_body_bytes,
                "starting prover requester JSON-RPC service"
            );
            let requester_handle = requester_rpc_server
                .start(ProverRequesterApiServer::into_rpc(prover_server.clone()));

            info!(
                addr = %worker_local_addr,
                max_request_body_bytes = config.worker_max_request_body_bytes,
                max_response_body_bytes = config.worker_max_response_body_bytes,
                "starting prover worker JSON-RPC service"
            );
            let worker_handle =
                worker_rpc_server.start(ProverWorkerApiServer::into_rpc(prover_server));

            let poller_cancel = CancellationToken::new();
            let _poller_guard = poller_cancel.clone().drop_guard();
            let mut status_handle = spawn_poller(repo, poller_cancel.clone());
            let mut status_done = false;
            let mut requester_done = false;
            let mut worker_done = false;

            ready.store(true, Ordering::Release);
            on_ready(requester_local_addr, worker_local_addr);

            let outcome = tokio::select! {
                biased;
                () = cancel.cancelled() => {
                    info!("shutdown signal received, draining prover service");
                    Ok(())
                }
                res = &mut health_handle => {
                    health_done = true;
                    Self::health_exit_error(res)
                }
                res = &mut status_handle => {
                    status_done = true;
                    match res {
                        Ok(()) => Err(eyre!("status poller exited unexpectedly")),
                        Err(err) => Err(eyre!("status poller task failed: {err}")),
                    }
                }
                () = requester_handle.clone().stopped() => {
                    requester_done = true;
                    Err(eyre!("requester RPC server stopped unexpectedly"))
                }
                () = worker_handle.clone().stopped() => {
                    worker_done = true;
                    Err(eyre!("worker RPC server stopped unexpectedly"))
                }
            };

            ready.store(false, Ordering::Release);
            poller_cancel.cancel();
            let _ = requester_handle.stop();
            let _ = worker_handle.stop();

            let drain_deadline = Instant::now() + Self::SHUTDOWN_DRAIN_TIMEOUT;
            let requester_drain = async {
                if !requester_done {
                    requester_handle.stopped().await;
                    requester_done = true;
                }
            };
            let worker_drain = async {
                if !worker_done {
                    worker_handle.stopped().await;
                    worker_done = true;
                }
            };
            let poller_drain = async {
                if !status_done {
                    if let Err(err) = (&mut status_handle).await {
                        warn!(error = %err, "status poller task panicked during shutdown");
                    }
                    status_done = true;
                }
            };

            if tokio::time::timeout_at(drain_deadline, async {
                tokio::join!(requester_drain, worker_drain, poller_drain);
            })
            .await
            .is_err()
            {
                warn!(
                    timeout_secs = Self::SHUTDOWN_DRAIN_TIMEOUT.as_secs(),
                    requester_rpc_done = requester_done,
                    worker_rpc_done = worker_done,
                    status_poller_done = status_done,
                    "timed out draining JSON-RPC servers and status poller"
                );
                if !status_done {
                    status_handle.abort();
                    let _ = status_handle.await;
                }
            }

            outcome
        }
        .await;

        Self::finalize_shutdown(
            &health_cancel,
            &mut health_handle,
            &mut health_done,
            repo_to_close.as_ref(),
        )
        .await;

        run_result
    }
}

#[cfg(test)]
mod tests {
    use std::{num::NonZeroU32, sync::atomic::AtomicBool};

    use jsonrpsee::{
        RpcModule,
        types::error::{BATCHES_NOT_SUPPORTED_CODE, OVERSIZED_RESPONSE_CODE},
    };
    use sqlx::{
        PgPool,
        postgres::{PgConnectOptions, PgSslMode},
    };
    use tokio::{
        io::{AsyncReadExt, AsyncWriteExt},
        net::{TcpListener, TcpStream},
        sync::{Notify, oneshot},
    };

    use super::*;
    use crate::{WorkerApiConfig, WorkerQueueConfig};

    fn test_server_config() -> ServerConfig {
        ServerConfig {
            max_proof_retries: 3,
            worker: WorkerApiConfig::default(),
            worker_queue: WorkerQueueConfig::default(),
        }
    }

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
        }
    }

    fn lazy_repo() -> ProofRequestRepo {
        let pool = PgPool::connect_lazy_with(PgConnectOptions::new());
        ProofRequestRepo::new(pool)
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

    async fn start_test_health(
        addr_tx: oneshot::Sender<SocketAddr>,
        ready: Arc<AtomicBool>,
        health_cancel: CancellationToken,
    ) -> eyre::Result<JoinHandle<eyre::Result<()>>> {
        let health_server = HealthServer::bind("127.0.0.1:0".parse().expect("valid loopback addr"))
            .await
            .expect("test health server should bind");
        let _ = addr_tx.send(health_server.local_addr());
        Ok(tokio::spawn(health_server.serve(ready, health_cancel)))
    }

    async fn try_http_request(addr: SocketAddr, request: &str) -> Option<(u16, String)> {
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

    fn http_get_request(path: &str) -> String {
        format!("GET {path} HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n")
    }

    async fn http_get(addr: SocketAddr, path: &str) -> (u16, String) {
        try_http_request(addr, &http_get_request(path))
            .await
            .expect("HTTP GET should return a valid response")
    }

    async fn send_raw_rpc(addr: SocketAddr, body: &str) -> (u16, String) {
        let request = format!(
            "POST / HTTP/1.1\r\nHost: localhost\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
            body.len(),
            body
        );
        try_http_request(addr, &request).await.expect("RPC POST should return a valid response")
    }

    async fn wait_for_health_status(addr: SocketAddr, path: &str, expected: u16) {
        let request = http_get_request(path);
        tokio::time::timeout(Duration::from_secs(2), async {
            loop {
                if let Some((status, _)) = try_http_request(addr, &request).await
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

    #[test]
    fn config_validate_rejects_zero_limits_and_non_positive_intervals() {
        ephemeral_config().validate().expect("default test config should be valid");

        for (label, mutate) in [
            (
                "requester_max_request_body_bytes",
                (|c: &mut ProverServiceConfig| c.requester_max_request_body_bytes = 0)
                    as fn(&mut ProverServiceConfig),
            ),
            ("requester_max_response_body_bytes", |c: &mut ProverServiceConfig| {
                c.requester_max_response_body_bytes = 0
            }),
            ("worker_max_request_body_bytes", |c: &mut ProverServiceConfig| {
                c.worker_max_request_body_bytes = 0
            }),
            ("worker_max_response_body_bytes", |c: &mut ProverServiceConfig| {
                c.worker_max_response_body_bytes = 0
            }),
            ("status_poller_interval_secs", |c: &mut ProverServiceConfig| {
                c.status_poller_interval_secs = 0
            }),
            ("stuck_request_timeout_mins", |c: &mut ProverServiceConfig| {
                c.stuck_request_timeout_mins = 0
            }),
            ("stuck_request_timeout_mins", |c: &mut ProverServiceConfig| {
                c.stuck_request_timeout_mins = -5
            }),
        ] {
            let mut cfg = ephemeral_config();
            mutate(&mut cfg);
            let err = cfg.validate().expect_err("invalid config should be rejected");
            assert!(err.to_string().contains(label), "error should name {label}, got: {err}");
        }
    }

    #[test]
    fn config_validate_rejects_conflicting_non_zero_listen_addrs() {
        let mut exact_conflict = ephemeral_config();
        exact_conflict.health_listen_addr = "127.0.0.1:9000".parse().unwrap();
        exact_conflict.requester_rpc_listen_addr = "127.0.0.1:9000".parse().unwrap();
        let err = exact_conflict.validate().expect_err("identical non-zero ports should conflict");
        assert!(err.to_string().contains("conflicts with"), "got: {err}");

        let mut wildcard_conflict = ephemeral_config();
        wildcard_conflict.requester_rpc_listen_addr =
            SocketAddr::from((std::net::Ipv4Addr::UNSPECIFIED, 9000));
        wildcard_conflict.worker_rpc_listen_addr = "127.0.0.1:9000".parse().unwrap();
        let err = wildcard_conflict
            .validate()
            .expect_err("wildcard and loopback on same port should conflict");
        assert!(err.to_string().contains("conflicts with"), "got: {err}");

        let mut distinct_ips = ephemeral_config();
        distinct_ips.requester_rpc_listen_addr = "127.0.0.1:9000".parse().unwrap();
        distinct_ips.worker_rpc_listen_addr = "127.0.0.2:9000".parse().unwrap();
        distinct_ips.validate().expect("distinct non-wildcard IPs on same port should be allowed");
    }

    #[tokio::test]
    async fn run_rejects_invalid_server_config_before_binding_health_port() {
        let occupied = TcpListener::bind("127.0.0.1:0").await.expect("bind occupied port");
        let mut config = ephemeral_config();
        config.health_listen_addr = occupied.local_addr().expect("read occupied addr");

        let mut invalid_worker = test_server_config();
        invalid_worker.worker.default_lock_duration_seconds = 0;

        let err = ProverService::run(
            unreachable_db_config(),
            invalid_worker,
            config,
            CancellationToken::new(),
        )
        .await
        .expect_err("invalid WorkerApiConfig should return Err before binding health server");
        assert!(
            err.to_string().contains("default lock duration"),
            "expected validation error before bind, got: {err:#}"
        );

        let mut negative_retries = test_server_config();
        negative_retries.max_proof_retries = -1;
        let err = ProverService::run(
            unreachable_db_config(),
            negative_retries,
            config,
            CancellationToken::new(),
        )
        .await
        .expect_err("negative max_proof_retries should fail before binding health server");
        assert!(
            err.to_string().contains("max_proof_retries"),
            "expected validation error before bind, got: {err:#}"
        );
        drop(occupied);
    }

    #[tokio::test]
    async fn run_rejects_invalid_config_before_binding_health_port() {
        let occupied = TcpListener::bind("127.0.0.1:0").await.expect("bind occupied port");
        let mut config = ephemeral_config();
        config.health_listen_addr = occupied.local_addr().expect("read occupied addr");
        config.status_poller_interval_secs = 0;

        let err = ProverService::run(
            unreachable_db_config(),
            test_server_config(),
            config,
            CancellationToken::new(),
        )
        .await
        .expect_err("invalid config should fail before binding health server");
        assert!(
            err.to_string().contains("status_poller_interval_secs"),
            "expected validation error before bind, got: {err:#}"
        );
        drop(occupied);
    }

    #[tokio::test]
    async fn run_returns_immediately_when_pre_cancelled() {
        let occupied = TcpListener::bind("127.0.0.1:0").await.expect("bind occupied port");
        let mut config = ephemeral_config();
        config.health_listen_addr = occupied.local_addr().expect("read occupied addr");

        let cancel = CancellationToken::new();
        cancel.cancel();

        let result =
            ProverService::run(unreachable_db_config(), test_server_config(), config, cancel).await;

        assert!(
            result.is_ok(),
            "pre-cancelled run should exit cleanly before binding health or DB: {result:?}"
        );
        drop(occupied);
    }

    #[tokio::test]
    async fn run_returns_error_when_health_port_is_in_use() {
        let occupied = TcpListener::bind("127.0.0.1:0").await.expect("bind occupied port");
        let mut config = ephemeral_config();
        config.health_listen_addr = occupied.local_addr().expect("read occupied addr");

        let err = ProverService::run(
            unreachable_db_config(),
            test_server_config(),
            config,
            CancellationToken::new(),
        )
        .await
        .expect_err("occupied health port should fail startup");
        assert!(
            err.to_string().contains("failed to bind health server"),
            "unexpected bind error: {err:#}"
        );
        drop(occupied);
    }

    #[tokio::test]
    async fn run_serves_healthz_200_and_readyz_503_during_db_init_and_cancels_cleanly() {
        let cancel = CancellationToken::new();
        let (health_addr_tx, health_addr_rx) = oneshot::channel();
        let (init_started_tx, init_started_rx) = oneshot::channel();

        let service_cancel = cancel.clone();
        let handle = tokio::spawn(async move {
            ProverService::run_lifecycle(
                test_server_config(),
                ephemeral_config(),
                service_cancel,
                move |ready, health_cancel| start_test_health(health_addr_tx, ready, health_cancel),
                async move {
                    let _ = init_started_tx.send(());
                    std::future::pending::<eyre::Result<ProofRequestRepo>>().await
                },
                |_repo, _cancel| tokio::spawn(async {}),
                |_, _| {},
            )
            .await
        });

        let health_addr = health_addr_rx.await.expect("health server should bind");
        init_started_rx.await.expect("DB init should have started");

        wait_for_health_status(health_addr, "/healthz", 200).await;
        let (ready_status, _) = http_get(health_addr, "/readyz").await;
        assert_eq!(ready_status, 503, "/readyz must return 503 while DB init is pending");

        cancel.cancel();

        let result = tokio::time::timeout(Duration::from_secs(5), handle)
            .await
            .expect("service should stop promptly when cancelled during DB init")
            .expect("service task should not panic");
        assert!(result.is_ok(), "cancellation during DB init should exit cleanly: {result:?}");
        assert!(
            TcpStream::connect(health_addr).await.is_err(),
            "health listener should be closed after shutdown"
        );
    }

    #[tokio::test]
    async fn run_stops_health_when_db_init_fails() {
        let (health_addr_tx, health_addr_rx) = oneshot::channel();

        let result = ProverService::run_lifecycle(
            test_server_config(),
            ephemeral_config(),
            CancellationToken::new(),
            move |ready, health_cancel| start_test_health(health_addr_tx, ready, health_cancel),
            async { Err(eyre!("simulated postgres failure")) },
            |_repo, _cancel| tokio::spawn(async {}),
            |_, _| {},
        )
        .await;

        let health_addr = health_addr_rx.await.expect("health server should bind");
        let err = result.expect_err("DB init error should propagate");
        assert!(err.to_string().contains("simulated postgres failure"), "unexpected error: {err}");
        assert!(
            TcpStream::connect(health_addr).await.is_err(),
            "health listener should be closed after DB init failure"
        );
    }

    #[tokio::test]
    async fn run_returns_error_when_health_exits_during_db_init() {
        let err = ProverService::run_lifecycle(
            test_server_config(),
            ephemeral_config(),
            CancellationToken::new(),
            |_ready, _health_cancel| async {
                Ok(tokio::spawn(async { Err(eyre!("simulated health accept failure")) }))
            },
            std::future::pending::<eyre::Result<ProofRequestRepo>>(),
            |_repo, _cancel| tokio::spawn(async {}),
            |_, _| {},
        )
        .await
        .expect_err("health failure during DB init should fail startup");
        assert!(
            err.to_string().contains("health HTTP server failed: simulated health accept failure"),
            "unexpected error: {err:#}"
        );
    }

    #[tokio::test]
    async fn run_closes_pool_and_stops_health_when_rpc_bind_fails_after_db_init() {
        let occupied = TcpListener::bind("127.0.0.1:0").await.expect("bind occupied worker port");
        let occupied_addr = occupied.local_addr().expect("read occupied addr");

        let mut config = ephemeral_config();
        config.worker_rpc_listen_addr = occupied_addr;

        let repo = lazy_repo();
        let repo_for_init = repo.clone();
        let (health_addr_tx, health_addr_rx) = oneshot::channel();

        let result = ProverService::run_lifecycle(
            test_server_config(),
            config,
            CancellationToken::new(),
            move |ready, health_cancel| start_test_health(health_addr_tx, ready, health_cancel),
            async move { Ok(repo_for_init) },
            |_repo, _cancel| tokio::spawn(async {}),
            |_, _| {},
        )
        .await;

        let health_addr = health_addr_rx.await.expect("health server should bind");
        let err = result.expect_err("occupied worker port should fail startup");
        assert!(
            err.to_string().contains("failed to bind worker RPC server"),
            "bind error should name the failing RPC server, got: {err:#}"
        );
        assert!(repo.is_closed(), "DB pool should be closed when RPC bind fails after DB init");
        assert!(
            TcpStream::connect(health_addr).await.is_err(),
            "health listener should be stopped when RPC bind fails"
        );

        drop(occupied);
    }

    #[tokio::test]
    async fn bind_rpc_servers_enforces_asymmetric_limits_and_disables_batches() {
        let mut config = ephemeral_config();
        config.requester_max_request_body_bytes = 512;
        config.requester_max_response_body_bytes = 4096;
        config.worker_max_request_body_bytes = 4096;
        config.worker_max_response_body_bytes = 512;

        let (requester_server, worker_server) =
            ProverService::bind_rpc_servers(&config).await.expect("RPC servers should bind");
        let requester_addr = requester_server.local_addr().expect("read requester addr");
        let worker_addr = worker_server.local_addr().expect("read worker addr");

        let echo_module = || {
            let mut module = RpcModule::new(());
            module
                .register_method("test_echo", |params, _, _| {
                    let (resp_len, _padding): (usize, String) = params.parse()?;
                    Ok::<String, jsonrpsee::types::ErrorObjectOwned>("x".repeat(resp_len))
                })
                .expect("test_echo method should register");
            module
        };

        let requester_handle = requester_server.start(echo_module());
        let worker_handle = worker_server.start(echo_module());

        // Asymmetric request-body enforcement: requester cap 512 B, worker cap 4096 B.
        let medium_req = format!(
            r#"{{"jsonrpc":"2.0","id":1,"method":"test_echo","params":[10,"{}"]}}"#,
            "a".repeat(700)
        );
        let (req_status, _) = send_raw_rpc(requester_addr, &medium_req).await;
        assert_eq!(req_status, 413, "requester should reject >512 B request");
        let (worker_status, _) = send_raw_rpc(worker_addr, &medium_req).await;
        assert_eq!(worker_status, 200, "worker should accept 700 B request under 4096 B cap");

        let huge_req = format!(
            r#"{{"jsonrpc":"2.0","id":1,"method":"test_echo","params":[10,"{}"]}}"#,
            "a".repeat(5000)
        );
        let (worker_huge_status, _) = send_raw_rpc(worker_addr, &huge_req).await;
        assert_eq!(worker_huge_status, 413, "worker should reject >4096 B request");

        // Asymmetric response-body enforcement: requester cap 4096 B, worker cap 512 B.
        let medium_resp_req = r#"{"jsonrpc":"2.0","id":1,"method":"test_echo","params":[700,""]}"#;
        let (req_med_status, req_med_body) = send_raw_rpc(requester_addr, medium_resp_req).await;
        assert_eq!(req_med_status, 200);
        assert!(
            req_med_body.contains(&"x".repeat(700)),
            "requester should allow 700 B response under 4096 B cap, got: {req_med_body}"
        );
        let (worker_med_status, worker_med_body) = send_raw_rpc(worker_addr, medium_resp_req).await;
        assert_eq!(worker_med_status, 200);
        assert_eq!(
            parse_rpc_error_code(&worker_med_body),
            OVERSIZED_RESPONSE_CODE,
            "worker should reject 700 B response above 512 B cap, got: {worker_med_body}"
        );

        let huge_resp_req = r#"{"jsonrpc":"2.0","id":1,"method":"test_echo","params":[5000,""]}"#;
        let (req_huge_status, req_huge_body) = send_raw_rpc(requester_addr, huge_resp_req).await;
        assert_eq!(req_huge_status, 200);
        assert_eq!(
            parse_rpc_error_code(&req_huge_body),
            OVERSIZED_RESPONSE_CODE,
            "requester should reject 5000 B response above 4096 B cap, got: {req_huge_body}"
        );

        // Batch requests disabled on both servers.
        let batch_req = r#"[{"jsonrpc":"2.0","id":1,"method":"test_echo","params":[1,""]}]"#;
        for (label, addr) in [("requester", requester_addr), ("worker", worker_addr)] {
            let (status, body) = send_raw_rpc(addr, batch_req).await;
            assert_eq!(status, 200, "{label} should return JSON-RPC error for batch");
            assert_eq!(
                parse_rpc_error_code(&body),
                BATCHES_NOT_SUPPORTED_CODE,
                "{label} should disable batch requests, got: {body}"
            );
        }

        let _ = requester_handle.stop();
        let _ = worker_handle.stop();
        requester_handle.stopped().await;
        worker_handle.stopped().await;
    }

    #[tokio::test]
    async fn run_serves_readyz_200_flips_to_503_during_drain_joins_poller_and_closes_pool() {
        let repo = lazy_repo();
        let repo_for_init = repo.clone();
        let cancel = CancellationToken::new();
        let (health_addr_tx, health_addr_rx) = oneshot::channel();
        let (ready_tx, ready_rx) = oneshot::channel();
        let poller_cancelled = Arc::new(Notify::new());
        let allow_poller_exit = Arc::new(Notify::new());
        let poller_finished = Arc::new(AtomicBool::new(false));

        let poller_cancelled_task = Arc::clone(&poller_cancelled);
        let allow_poller_exit_task = Arc::clone(&allow_poller_exit);
        let poller_finished_task = Arc::clone(&poller_finished);

        let service_cancel = cancel.clone();
        let handle = tokio::spawn(async move {
            ProverService::run_lifecycle(
                test_server_config(),
                ephemeral_config(),
                service_cancel,
                move |ready, health_cancel| start_test_health(health_addr_tx, ready, health_cancel),
                async move { Ok(repo_for_init) },
                move |_repo, poller_cancel| {
                    tokio::spawn(async move {
                        poller_cancel.cancelled().await;
                        poller_cancelled_task.notify_one();
                        allow_poller_exit_task.notified().await;
                        poller_finished_task.store(true, Ordering::SeqCst);
                    })
                },
                move |requester_addr, worker_addr| {
                    let _ = ready_tx.send((requester_addr, worker_addr));
                },
            )
            .await
        });

        let health_addr = health_addr_rx.await.expect("health server should bind");
        let (requester_addr, worker_addr) =
            ready_rx.await.expect("service should report ready addresses");

        wait_for_health_status(health_addr, "/readyz", 200).await;
        let (healthz_status, _) = http_get(health_addr, "/healthz").await;
        assert_eq!(healthz_status, 200);

        // Confirm both production RPC endpoints are live and reject batch requests.
        let batch_req = r#"[{"jsonrpc":"2.0","id":1,"method":"prover_getProof","params":[]}]"#;
        for addr in [requester_addr, worker_addr] {
            let (status, body) = send_raw_rpc(addr, batch_req).await;
            assert_eq!(status, 200);
            assert_eq!(parse_rpc_error_code(&body), BATCHES_NOT_SUPPORTED_CODE, "got: {body}");
        }

        // Trigger shutdown; hold the poller open to verify /readyz flips to 503 during drain.
        cancel.cancel();
        poller_cancelled.notified().await;

        let (ready_during_drain, _) = http_get(health_addr, "/readyz").await;
        assert_eq!(ready_during_drain, 503, "/readyz must return 503 while draining");
        let (health_during_drain, _) = http_get(health_addr, "/healthz").await;
        assert_eq!(health_during_drain, 200, "/healthz stays 200 during drain");
        assert!(!repo.is_closed(), "DB pool should stay open until poller drain completes");

        allow_poller_exit.notify_one();

        let result = tokio::time::timeout(Duration::from_secs(5), handle)
            .await
            .expect("service should finish shutting down promptly")
            .expect("service task should not panic");
        assert!(result.is_ok(), "graceful shutdown should return Ok(()): {result:?}");
        assert!(poller_finished.load(Ordering::SeqCst), "status poller must be joined");
        assert!(repo.is_closed(), "DB pool should be closed on shutdown");
        assert!(
            TcpStream::connect(health_addr).await.is_err(),
            "health listener should be closed after shutdown"
        );
    }

    #[tokio::test]
    async fn run_drains_in_flight_rpc_before_closing_pool_and_closes_listeners() {
        let repo = lazy_repo();
        let repo_for_init = repo.clone();
        let cancel = CancellationToken::new();
        let (health_addr_tx, health_addr_rx) = oneshot::channel();
        let (ready_tx, ready_rx) = oneshot::channel();

        let service_cancel = cancel.clone();
        let handle = tokio::spawn(async move {
            ProverService::run_lifecycle(
                test_server_config(),
                ephemeral_config(),
                service_cancel,
                move |ready, health_cancel| start_test_health(health_addr_tx, ready, health_cancel),
                async move { Ok(repo_for_init) },
                |_repo, poller_cancel| tokio::spawn(async move { poller_cancel.cancelled().await }),
                move |requester_addr, worker_addr| {
                    let _ = ready_tx.send((requester_addr, worker_addr));
                },
            )
            .await
        });

        let health_addr = health_addr_rx.await.expect("health server should bind");
        let (requester_addr, worker_addr) =
            ready_rx.await.expect("service should report ready addresses");
        wait_for_health_status(health_addr, "/readyz", 200).await;

        // Establish a live HTTP/1.1 keep-alive connection first so hyper has definitely accepted
        // the socket and entered `serve_connection_with_upgrades` before shutdown begins.
        let body = r#"[{"jsonrpc":"2.0","id":1,"method":"prover_getProof","params":[]}]"#;
        let warmup = format!(
            "POST / HTTP/1.1\r\nHost: localhost\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: keep-alive\r\n\r\n{}",
            body.len(),
            body
        );
        let mut in_flight =
            TcpStream::connect(requester_addr).await.expect("connect to live requester RPC");
        in_flight.write_all(warmup.as_bytes()).await.expect("write warmup RPC request");
        in_flight.flush().await.expect("flush warmup RPC request");
        let mut warmup_resp = Vec::new();
        let mut chunk = [0u8; 512];
        let warmup_str = loop {
            let n = in_flight.read(&mut chunk).await.expect("read warmup RPC response");
            assert!(n > 0, "warmup RPC connection closed unexpectedly");
            warmup_resp.extend_from_slice(&chunk[..n]);
            let text = String::from_utf8(warmup_resp.clone()).expect("valid UTF-8 warmup response");
            if let Some((headers, body_part)) = text.split_once("\r\n\r\n") {
                let content_len = headers
                    .lines()
                    .find_map(|line| {
                        let (k, v) = line.split_once(':')?;
                        k.eq_ignore_ascii_case("content-length")
                            .then(|| v.trim().parse::<usize>().ok())
                            .flatten()
                    })
                    .expect("warmup response should include Content-Length");
                if body_part.len() >= content_len {
                    break text;
                }
            }
        };
        assert!(
            warmup_str.starts_with("HTTP/1.1 200"),
            "warmup request should succeed before shutdown: {warmup_str}"
        );

        // Start a second RPC request on the active connection and hold the second half of its
        // body so the request stays in flight across shutdown.
        let (first_half, second_half) = body.split_at(body.len() / 2);
        let head = format!(
            "POST / HTTP/1.1\r\nHost: localhost\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
            body.len(),
            first_half
        );
        in_flight.write_all(head.as_bytes()).await.expect("write partial RPC request");
        in_flight.flush().await.expect("flush partial RPC request");
        tokio::time::sleep(Duration::from_millis(25)).await;

        // Trigger shutdown while the RPC request is still in flight.
        cancel.cancel();
        wait_for_health_status(health_addr, "/readyz", 503).await;

        let (health_during_drain, _) = http_get(health_addr, "/healthz").await;
        assert_eq!(health_during_drain, 200, "/healthz stays 200 while RPC drains");
        assert!(!handle.is_finished(), "service must wait for in-flight RPC before exiting");
        assert!(!repo.is_closed(), "DB pool must stay open while in-flight RPC drains");

        // Complete the in-flight request and verify the client receives the full response.
        in_flight.write_all(second_half.as_bytes()).await.expect("write remaining RPC body");
        let mut raw = Vec::new();
        in_flight.read_to_end(&mut raw).await.expect("read drained RPC response");
        let response = String::from_utf8(raw).expect("response should be valid UTF-8");
        assert!(
            response.starts_with("HTTP/1.1 200"),
            "in-flight RPC should complete with HTTP 200, got: {response}"
        );
        assert_eq!(parse_rpc_error_code(&response), BATCHES_NOT_SUPPORTED_CODE, "got: {response}");

        let result = tokio::time::timeout(Duration::from_secs(5), handle)
            .await
            .expect("service should exit promptly once in-flight RPC finishes")
            .expect("service task should not panic");
        assert!(result.is_ok(), "graceful RPC drain should return Ok(()): {result:?}");
        assert!(repo.is_closed(), "DB pool should be closed after RPC drain");
        assert!(
            TcpStream::connect(requester_addr).await.is_err(),
            "requester RPC listener should be closed after shutdown"
        );
        assert!(
            TcpStream::connect(worker_addr).await.is_err(),
            "worker RPC listener should be closed after shutdown"
        );
        assert!(
            TcpStream::connect(health_addr).await.is_err(),
            "health listener should be closed after shutdown"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn run_aborts_hung_poller_after_drain_timeout_and_closes_pool() {
        let repo = lazy_repo();
        let repo_for_init = repo.clone();
        let cancel = CancellationToken::new();
        let (health_addr_tx, _health_addr_rx) = oneshot::channel();
        let (ready_tx, ready_rx) = oneshot::channel();
        let poller_dropped = Arc::new(AtomicBool::new(false));
        let poller_dropped_task = Arc::clone(&poller_dropped);

        let service_cancel = cancel.clone();
        let handle = tokio::spawn(async move {
            ProverService::run_lifecycle(
                test_server_config(),
                ephemeral_config(),
                service_cancel,
                move |ready, health_cancel| start_test_health(health_addr_tx, ready, health_cancel),
                async move { Ok(repo_for_init) },
                move |_repo, _poller_cancel| {
                    tokio::spawn(async move {
                        let _flag = DropFlag(poller_dropped_task);
                        std::future::pending::<()>().await;
                    })
                },
                move |requester_addr, worker_addr| {
                    let _ = ready_tx.send((requester_addr, worker_addr));
                },
            )
            .await
        });

        let _addrs = ready_rx.await.expect("service should report ready");
        let before_cancel = Instant::now();
        cancel.cancel();

        let result = handle.await.expect("service task should not panic");
        assert!(
            result.is_ok(),
            "graceful shutdown after poller abort should return Ok(()): {result:?}"
        );
        assert!(
            before_cancel.elapsed() >= ProverService::SHUTDOWN_DRAIN_TIMEOUT,
            "shutdown should wait for the full Phase-1 drain deadline before aborting poller"
        );
        assert!(poller_dropped.load(Ordering::SeqCst), "hung poller task should be aborted");
        assert!(repo.is_closed(), "DB pool should be closed after drain timeout");
    }

    #[tokio::test(start_paused = true)]
    async fn run_aborts_hung_health_server_after_finalize_timeout_and_closes_pool() {
        let repo = lazy_repo();
        let repo_for_init = repo.clone();
        let cancel = CancellationToken::new();
        let (ready_tx, ready_rx) = oneshot::channel();
        let health_dropped = Arc::new(AtomicBool::new(false));
        let health_dropped_task = Arc::clone(&health_dropped);

        let service_cancel = cancel.clone();
        let handle = tokio::spawn(async move {
            ProverService::run_lifecycle(
                test_server_config(),
                ephemeral_config(),
                service_cancel,
                move |_ready, _health_cancel| async move {
                    Ok(tokio::spawn(async move {
                        let _flag = DropFlag(health_dropped_task);
                        std::future::pending::<eyre::Result<()>>().await
                    }))
                },
                async move { Ok(repo_for_init) },
                |_repo, poller_cancel| tokio::spawn(async move { poller_cancel.cancelled().await }),
                move |requester_addr, worker_addr| {
                    let _ = ready_tx.send((requester_addr, worker_addr));
                },
            )
            .await
        });

        let _addrs = ready_rx.await.expect("service should report ready");
        let before_cancel = Instant::now();
        cancel.cancel();

        let result = handle.await.expect("service task should not panic");
        assert!(
            result.is_ok(),
            "graceful shutdown after health abort should return Ok(()): {result:?}"
        );
        assert!(
            before_cancel.elapsed() >= ProverService::SHUTDOWN_FINALIZE_TIMEOUT,
            "shutdown should wait for the full Phase-2 finalize deadline before aborting health"
        );
        assert!(health_dropped.load(Ordering::SeqCst), "hung health task should be aborted");
        assert!(repo.is_closed(), "DB pool should be closed during finalize");
    }

    #[tokio::test]
    async fn run_returns_error_and_closes_pool_on_unexpected_poller_exit() {
        let repo = lazy_repo();
        let repo_for_init = repo.clone();
        let (health_addr_tx, health_addr_rx) = oneshot::channel();

        let result = ProverService::run_lifecycle(
            test_server_config(),
            ephemeral_config(),
            CancellationToken::new(),
            move |ready, health_cancel| start_test_health(health_addr_tx, ready, health_cancel),
            async move { Ok(repo_for_init) },
            |_repo, _poller_cancel| tokio::spawn(async {}),
            |_, _| {},
        )
        .await;

        let health_addr = health_addr_rx.await.expect("health server should bind");
        let err = result.expect_err("unexpected poller exit should return an error");
        assert!(err.to_string().contains("status poller exited unexpectedly"), "got: {err}");
        assert!(repo.is_closed(), "DB pool should be closed after poller exit");
        assert!(TcpStream::connect(health_addr).await.is_err(), "health listener should close");
    }

    #[tokio::test]
    async fn run_returns_error_and_closes_pool_on_unexpected_poller_panic() {
        let repo = lazy_repo();
        let repo_for_init = repo.clone();
        let (health_addr_tx, health_addr_rx) = oneshot::channel();

        let result = ProverService::run_lifecycle(
            test_server_config(),
            ephemeral_config(),
            CancellationToken::new(),
            move |ready, health_cancel| start_test_health(health_addr_tx, ready, health_cancel),
            async move { Ok(repo_for_init) },
            |_repo, _poller_cancel| {
                tokio::spawn(async {
                    panic!("simulated poller panic");
                })
            },
            |_, _| {},
        )
        .await;

        let health_addr = health_addr_rx.await.expect("health server should bind");
        let err = result.expect_err("unexpected poller panic should return an error");
        assert!(err.to_string().contains("status poller task failed"), "got: {err}");
        assert!(repo.is_closed(), "DB pool should be closed after poller panic");
        assert!(TcpStream::connect(health_addr).await.is_err(), "health listener should close");
    }

    #[tokio::test]
    async fn run_drains_and_closes_pool_on_unexpected_health_exit_during_steady_state() {
        let repo = lazy_repo();
        let repo_for_init = repo.clone();
        let (ready_flag_tx, ready_flag_rx) = oneshot::channel();
        let trigger_health_exit = Arc::new(Notify::new());
        let trigger_health_exit_task = Arc::clone(&trigger_health_exit);
        let poller_finished = Arc::new(AtomicBool::new(false));
        let poller_finished_task = Arc::clone(&poller_finished);
        let (ready_tx, ready_rx) = oneshot::channel();

        let handle = tokio::spawn(async move {
            ProverService::run_lifecycle(
                test_server_config(),
                ephemeral_config(),
                CancellationToken::new(),
                move |ready, _health_cancel| async move {
                    let _ = ready_flag_tx.send(ready);
                    Ok(tokio::spawn(async move {
                        trigger_health_exit_task.notified().await;
                        Ok(())
                    }))
                },
                async move { Ok(repo_for_init) },
                move |_repo, poller_cancel| {
                    tokio::spawn(async move {
                        poller_cancel.cancelled().await;
                        poller_finished_task.store(true, Ordering::SeqCst);
                    })
                },
                move |requester_addr, worker_addr| {
                    let _ = ready_tx.send((requester_addr, worker_addr));
                },
            )
            .await
        });

        let ready = ready_flag_rx.await.expect("health starter should receive readiness flag");
        let (requester_addr, worker_addr) = ready_rx.await.expect("service should report ready");
        assert!(ready.load(Ordering::Acquire));

        trigger_health_exit.notify_one();

        let err = tokio::time::timeout(Duration::from_secs(5), handle)
            .await
            .expect("service should shut down promptly after health exit")
            .expect("service task should not panic")
            .expect_err("unexpected health exit should return an error");
        assert!(
            err.to_string().contains("health HTTP server exited unexpectedly"),
            "unexpected error: {err:#}"
        );
        assert!(!ready.load(Ordering::Acquire), "readiness flag should be cleared on exit");
        assert!(poller_finished.load(Ordering::SeqCst), "status poller should drain cleanly");
        assert!(repo.is_closed(), "DB pool should be closed after health exit");
        assert!(TcpStream::connect(requester_addr).await.is_err(), "requester RPC should close");
        assert!(TcpStream::connect(worker_addr).await.is_err(), "worker RPC should close");
    }
}
