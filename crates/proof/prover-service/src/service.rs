//! Runtime lifecycle orchestration for the prover service.

use std::{
    future::Future,
    net::SocketAddr,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};

use base_health::HealthServer;
use base_prover_service_db::{DatabaseConfig, ProofRequestRepo};
use base_prover_service_protocol::{ProverRequesterApiServer, ProverWorkerApiServer};
use eyre::{WrapErr as _, eyre};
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
        let max_proof_retries = server_config.max_proof_retries;
        let worker_queue = server_config.worker_queue;
        let poller_interval_secs = config.status_poller_interval_secs;
        let stuck_timeout_mins = config.stuck_request_timeout_mins;

        Self::run_with(
            server_config,
            config,
            cancel,
            move |_health_addr| async move {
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
            |_health_addr, _requester_addr, _worker_addr| {},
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
                "timed out shutting down health server and closing database pool"
            );
            if !*health_done {
                health_handle.abort();
                let _ = health_handle.await;
                *health_done = true;
            }
        }
    }

    async fn run_with<FInit, InitFut, FPoller, FReady>(
        server_config: ServerConfig,
        config: ProverServiceConfig,
        cancel: CancellationToken,
        init_repo: FInit,
        spawn_poller: FPoller,
        on_ready: FReady,
    ) -> eyre::Result<()>
    where
        FInit: FnOnce(SocketAddr) -> InitFut,
        InitFut: Future<Output = eyre::Result<ProofRequestRepo>>,
        FPoller: FnOnce(ProofRequestRepo, CancellationToken) -> JoinHandle<()>,
        FReady: FnOnce(SocketAddr, SocketAddr, SocketAddr),
    {
        if cancel.is_cancelled() {
            info!("shutdown signal already received before startup; skipping initialization");
            return Ok(());
        }

        let ready = Arc::new(AtomicBool::new(false));
        let health_cancel = CancellationToken::new();
        let _health_guard = health_cancel.clone().drop_guard();
        let health_server = HealthServer::bind(config.health_listen_addr).await?;
        let health_addr = health_server.local_addr();
        info!(addr = %health_addr, "starting prover health HTTP server");
        let mut health_handle =
            tokio::spawn(health_server.serve(Arc::clone(&ready), health_cancel.clone()));
        let mut health_done = false;
        let mut repo_to_close: Option<ProofRequestRepo> = None;

        let run_result: eyre::Result<()> = async {
            let init_fut = init_repo(health_addr);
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
                res = init_fut => res?,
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

            ready.store(true, Ordering::Release);
            on_ready(health_addr, requester_local_addr, worker_local_addr);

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
                    Err(eyre!("requester RPC server stopped unexpectedly"))
                }
                () = worker_handle.clone().stopped() => {
                    Err(eyre!("worker RPC server stopped unexpectedly"))
                }
            };

            ready.store(false, Ordering::Release);
            poller_cancel.cancel();
            let _ = requester_handle.stop();
            let _ = worker_handle.stop();

            let drain_deadline = Instant::now() + Self::SHUTDOWN_DRAIN_TIMEOUT;
            let rpc_drain = async {
                tokio::join!(requester_handle.stopped(), worker_handle.stopped());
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
                tokio::join!(rpc_drain, poller_drain);
            })
            .await
            .is_err()
            {
                warn!(
                    timeout_secs = Self::SHUTDOWN_DRAIN_TIMEOUT.as_secs(),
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
    use std::sync::atomic::AtomicBool;

    use jsonrpsee::{
        RpcModule,
        types::error::{BATCHES_NOT_SUPPORTED_CODE, OVERSIZED_RESPONSE_CODE},
    };
    use sqlx::{PgPool, postgres::PgConnectOptions};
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

    #[tokio::test]
    async fn run_returns_immediately_when_pre_cancelled() {
        let cancel = CancellationToken::new();
        cancel.cancel();
        let init_called = Arc::new(AtomicBool::new(false));
        let init_called_clone = Arc::clone(&init_called);

        let result = ProverService::run_with(
            test_server_config(),
            ephemeral_config(),
            cancel,
            move |_| async move {
                init_called_clone.store(true, Ordering::SeqCst);
                Ok(lazy_repo())
            },
            |_repo, _cancel| tokio::spawn(async {}),
            |_, _, _| {},
        )
        .await;

        assert!(result.is_ok(), "pre-cancelled run should exit cleanly: {result:?}");
        assert!(
            !init_called.load(Ordering::SeqCst),
            "pre-cancelled run should skip database initialization"
        );
    }

    #[tokio::test]
    async fn run_serves_healthz_200_and_readyz_503_during_db_init_and_cancels_cleanly() {
        let cancel = CancellationToken::new();
        let (health_tx, health_rx) = oneshot::channel();
        let (init_started_tx, init_started_rx) = oneshot::channel();

        let service_cancel = cancel.clone();
        let handle = tokio::spawn(async move {
            ProverService::run_with(
                test_server_config(),
                ephemeral_config(),
                service_cancel,
                move |health_addr| async move {
                    let _ = health_tx.send(health_addr);
                    let _ = init_started_tx.send(());
                    std::future::pending::<eyre::Result<ProofRequestRepo>>().await
                },
                |_repo, _cancel| tokio::spawn(async {}),
                |_, _, _| {},
            )
            .await
        });

        let health_addr = health_rx.await.expect("health addr should be reported");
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
        let (health_tx, health_rx) = oneshot::channel();

        let result = ProverService::run_with(
            test_server_config(),
            ephemeral_config(),
            CancellationToken::new(),
            move |health_addr| async move {
                let _ = health_tx.send(health_addr);
                Err(eyre!("simulated postgres failure"))
            },
            |_repo, _cancel| tokio::spawn(async {}),
            |_, _, _| {},
        )
        .await;

        let err = result.expect_err("DB init error should propagate");
        assert!(err.to_string().contains("simulated postgres failure"), "unexpected error: {err}");

        let health_addr = health_rx.await.expect("health addr should be reported");
        assert!(
            TcpStream::connect(health_addr).await.is_err(),
            "health listener should be closed after DB init failure"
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
        let (health_tx, health_rx) = oneshot::channel();

        let result = ProverService::run_with(
            test_server_config(),
            config,
            CancellationToken::new(),
            move |health_addr| async move {
                let _ = health_tx.send(health_addr);
                Ok(repo_for_init)
            },
            |_repo, _cancel| tokio::spawn(async {}),
            |_, _, _| {},
        )
        .await;

        let err = result.expect_err("occupied worker port should fail startup");
        assert!(
            err.to_string().contains("failed to bind worker RPC server"),
            "bind error should name the failing RPC server, got: {err:#}"
        );
        assert!(repo.is_closed(), "DB pool should be closed when RPC bind fails after DB init");

        let health_addr = health_rx.await.expect("health addr should be reported");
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

        let (ready_tx, ready_rx) = oneshot::channel();
        let poller_cancelled = Arc::new(Notify::new());
        let allow_poller_exit = Arc::new(Notify::new());
        let poller_finished = Arc::new(AtomicBool::new(false));

        let poller_cancelled_task = Arc::clone(&poller_cancelled);
        let allow_poller_exit_task = Arc::clone(&allow_poller_exit);
        let poller_finished_task = Arc::clone(&poller_finished);

        let service_cancel = cancel.clone();
        let handle = tokio::spawn(async move {
            ProverService::run_with(
                test_server_config(),
                ephemeral_config(),
                service_cancel,
                move |_| async move { Ok(repo_for_init) },
                move |_repo, poller_cancel| {
                    tokio::spawn(async move {
                        poller_cancel.cancelled().await;
                        poller_cancelled_task.notify_one();
                        allow_poller_exit_task.notified().await;
                        poller_finished_task.store(true, Ordering::SeqCst);
                    })
                },
                move |health_addr, requester_addr, worker_addr| {
                    let _ = ready_tx.send((health_addr, requester_addr, worker_addr));
                },
            )
            .await
        });

        let (health_addr, requester_addr, worker_addr) =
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

    #[tokio::test(start_paused = true)]
    async fn run_aborts_hung_poller_after_drain_timeout_and_closes_pool() {
        let repo = lazy_repo();
        let repo_for_init = repo.clone();
        let cancel = CancellationToken::new();
        let (ready_tx, ready_rx) = oneshot::channel();
        let poller_dropped = Arc::new(AtomicBool::new(false));
        let poller_dropped_task = Arc::clone(&poller_dropped);

        struct DropFlag(Arc<AtomicBool>);
        impl Drop for DropFlag {
            fn drop(&mut self) {
                self.0.store(true, Ordering::SeqCst);
            }
        }

        let service_cancel = cancel.clone();
        let handle = tokio::spawn(async move {
            ProverService::run_with(
                test_server_config(),
                ephemeral_config(),
                service_cancel,
                move |_| async move { Ok(repo_for_init) },
                move |_repo, _poller_cancel| {
                    tokio::spawn(async move {
                        let _flag = DropFlag(poller_dropped_task);
                        std::future::pending::<()>().await;
                    })
                },
                move |health_addr, _, _| {
                    let _ = ready_tx.send(health_addr);
                },
            )
            .await
        });

        let _health_addr = ready_rx.await.expect("service should report ready");
        cancel.cancel();

        let result = handle.await.expect("service task should not panic");
        assert!(
            result.is_ok(),
            "graceful shutdown after poller abort should return Ok(()): {result:?}"
        );
        assert!(poller_dropped.load(Ordering::SeqCst), "hung poller task should be aborted");
        assert!(repo.is_closed(), "DB pool should be closed after drain timeout");
    }

    #[tokio::test]
    async fn run_returns_error_and_closes_pool_on_unexpected_poller_exit() {
        let repo = lazy_repo();
        let repo_for_init = repo.clone();
        let (ready_tx, ready_rx) = oneshot::channel();

        let result = ProverService::run_with(
            test_server_config(),
            ephemeral_config(),
            CancellationToken::new(),
            move |_| async move { Ok(repo_for_init) },
            |_repo, _poller_cancel| tokio::spawn(async {}),
            move |health_addr, _, _| {
                let _ = ready_tx.send(health_addr);
            },
        )
        .await;

        let err = result.expect_err("unexpected poller exit should return an error");
        assert!(err.to_string().contains("status poller exited unexpectedly"), "got: {err}");
        assert!(repo.is_closed(), "DB pool should be closed after poller exit");
        let health_addr = ready_rx.await.expect("health addr should be reported");
        assert!(TcpStream::connect(health_addr).await.is_err(), "health listener should close");
    }

    #[tokio::test]
    async fn run_returns_error_and_closes_pool_on_unexpected_poller_panic() {
        let repo = lazy_repo();
        let repo_for_init = repo.clone();
        let (ready_tx, ready_rx) = oneshot::channel();

        let result = ProverService::run_with(
            test_server_config(),
            ephemeral_config(),
            CancellationToken::new(),
            move |_| async move { Ok(repo_for_init) },
            |_repo, _poller_cancel| {
                tokio::spawn(async {
                    panic!("simulated poller panic");
                })
            },
            move |health_addr, _, _| {
                let _ = ready_tx.send(health_addr);
            },
        )
        .await;

        let err = result.expect_err("unexpected poller panic should return an error");
        assert!(err.to_string().contains("status poller task failed"), "got: {err}");
        assert!(repo.is_closed(), "DB pool should be closed after poller panic");
        let health_addr = ready_rx.await.expect("health addr should be reported");
        assert!(TcpStream::connect(health_addr).await.is_err(), "health listener should close");
    }
}
