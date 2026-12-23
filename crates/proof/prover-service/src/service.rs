//! Runtime lifecycle orchestration for the prover service.

use std::{
    future::Future,
    net::{IpAddr, SocketAddr},
    num::NonZeroU32,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};

use base_health::{BoundHealthServer, HealthServer};
use base_prover_service_db::{DatabaseConfig, ProofRequestRepo, ProverServiceMigrator};
use base_prover_service_protocol::{ProverRequesterApiServer, ProverWorkerApiServer};
use eyre::{WrapErr as _, bail, eyre};
use jsonrpsee::server::{
    BatchRequestConfig, Server, ServerConfig as JsonRpcServerConfig, ServerHandle,
};
use tokio::task::{JoinError, JoinHandle};
use tokio_util::sync::CancellationToken;
use tracing::{error, info, warn};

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
    /// Returns `true` when two non-ephemeral listen addresses conflict within the same IP family.
    ///
    /// Cross-family IPv4/IPv6 dual-stack behavior depends on the OS `IPV6_V6ONLY` setting and is
    /// left to `bind()`.
    fn listen_addrs_conflict(lhs: SocketAddr, rhs: SocketAddr) -> bool {
        if lhs.port() == 0 || lhs.port() != rhs.port() {
            return false;
        }
        match (lhs.ip(), rhs.ip()) {
            (IpAddr::V4(a), IpAddr::V4(b)) => a == b || a.is_unspecified() || b.is_unspecified(),
            (IpAddr::V6(a), IpAddr::V6(b)) => a == b || a.is_unspecified() || b.is_unspecified(),
            (IpAddr::V4(_), IpAddr::V6(_)) | (IpAddr::V6(_), IpAddr::V4(_)) => false,
        }
    }
}

/// Lifecycle coordinator for the prover-service HTTP servers and background status poller.
#[derive(Debug, Clone, Copy)]
pub struct ProverService {
    config: ProverServiceConfig,
    drain_timeout: Duration,
    finalize_timeout: Duration,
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
        Self {
            config,
            drain_timeout: Self::SHUTDOWN_DRAIN_TIMEOUT,
            finalize_timeout: Self::SHUTDOWN_FINALIZE_TIMEOUT,
        }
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

        let health_server = HealthServer::bind(self.config.health_listen_addr).await?;
        let init_repo = async move {
            let pool = db_config
                .init_pool()
                .await
                .map_err(|err| eyre!("failed to initialize database pool: {err:#}"))?;
            Ok(ProofRequestRepo::new(pool))
        };

        self.run_with_repo_init(health_server, init_repo, cancel).await
    }

    /// Connects to `PostgreSQL` with a single-connection pool and applies or baselines embedded
    /// migrations, cancelling cleanly with an error if `cancel` fires.
    ///
    /// # Errors
    ///
    /// Returns an error if `baseline` is unknown, `cancel` fires before or during migration,
    /// or connecting or migrating fails.
    pub async fn run_migrations(
        mut db_config: DatabaseConfig,
        baseline: Option<i64>,
        cancel: CancellationToken,
    ) -> eyre::Result<()> {
        if let Some(version) = baseline {
            ProverServiceMigrator::validate_baseline_version(version)?;
        }
        db_config.max_connections = NonZeroU32::MIN;

        Self::run_migrations_with(
            cancel,
            Self::SHUTDOWN_FINALIZE_TIMEOUT,
            async move {
                db_config
                    .init_pool()
                    .await
                    .map_err(|err| eyre!("failed to initialize database pool: {err:#}"))
            },
            |pool| async move {
                match baseline {
                    Some(version) => ProverServiceMigrator::baseline(&pool, version)
                        .await
                        .wrap_err("failed to baseline and apply prover-service migrations"),
                    None => ProverServiceMigrator::run(&pool)
                        .await
                        .wrap_err("failed to apply prover-service migrations"),
                }
            },
            |pool| async move { pool.close().await },
        )
        .await
    }

    async fn run_migrations_with<P, InitFut, MigrateFn, MigrateFut, CloseFn, CloseFut>(
        cancel: CancellationToken,
        close_timeout: Duration,
        init_pool: InitFut,
        run_migrate: MigrateFn,
        close_pool: CloseFn,
    ) -> eyre::Result<()>
    where
        P: Clone,
        InitFut: Future<Output = eyre::Result<P>>,
        MigrateFn: FnOnce(P) -> MigrateFut,
        MigrateFut: Future<Output = eyre::Result<()>>,
        CloseFn: FnOnce(P) -> CloseFut,
        CloseFut: Future<Output = ()>,
    {
        if cancel.is_cancelled() {
            return Err(eyre!("database migration cancelled before connecting"));
        }

        let pool = tokio::select! {
            biased;
            () = cancel.cancelled() => {
                return Err(eyre!("database migration cancelled before connecting"));
            }
            res = init_pool => res?,
        };

        let migrate_fut = run_migrate(pool.clone());
        let outcome = tokio::select! {
            biased;
            () = cancel.cancelled() => Err(eyre!("database migration cancelled by shutdown signal")),
            res = migrate_fut => res,
        };

        if tokio::time::timeout(close_timeout, close_pool(pool)).await.is_err() {
            warn!(timeout = ?close_timeout, "timed out closing database pool after migration");
        }

        outcome
    }

    async fn run_with_repo_init<InitFut>(
        self,
        health_server: BoundHealthServer,
        init_repo: InitFut,
        cancel: CancellationToken,
    ) -> eyre::Result<()>
    where
        InitFut: Future<Output = eyre::Result<ProofRequestRepo>>,
    {
        let ready = Arc::new(AtomicBool::new(false));
        let health_cancel = CancellationToken::new();
        let _health_guard = health_cancel.clone().drop_guard();
        let mut health_task =
            tokio::spawn(health_server.serve(Arc::clone(&ready), health_cancel.clone()));

        // Phase 1: connect Postgres while /healthz returns 200 and /readyz returns 503.
        let repo = tokio::select! {
            biased;
            () = cancel.cancelled() => {
                info!("shutdown signal received before database connection initialized");
                return self.finalize_shutdown(&health_cancel, Some(health_task), None).await;
            }
            res = &mut health_task => {
                let err = Self::health_exit_error(res);
                error!(error = %err, "health HTTP server exited unexpectedly during startup");
                return Err(err);
            }
            res = init_repo => match res {
                Ok(repo) => repo,
                Err(err) => {
                    let _ = self.finalize_shutdown(&health_cancel, Some(health_task), None).await;
                    return Err(err);
                }
            },
        };

        // Phase 2: bind both RPC listeners after Postgres is ready.
        let ((req_srv, req_addr), (wrk_srv, wrk_addr)) = tokio::select! {
            biased;
            () = cancel.cancelled() => {
                info!("shutdown signal received before starting RPC servers");
                return self.finalize_shutdown(&health_cancel, Some(health_task), Some(&repo)).await;
            }
            res = &mut health_task => {
                let err = Self::health_exit_error(res);
                error!(error = %err, "health HTTP server exited unexpectedly during startup");
                let _ = self.finalize_shutdown(&health_cancel, None, Some(&repo)).await;
                return Err(err);
            }
            res = self.bind_rpc_servers() => match res {
                Ok(servers) => servers,
                Err(err) => {
                    let _ = self
                        .finalize_shutdown(&health_cancel, Some(health_task), Some(&repo))
                        .await;
                    return Err(err);
                }
            },
        };

        let (requester, worker) =
            self.start_rpc_servers(&repo, (req_srv, req_addr), (wrk_srv, wrk_addr));

        let poller_cancel = CancellationToken::new();
        let _poller_guard = poller_cancel.clone().drop_guard();
        let poller = StatusPoller::new(
            repo.clone(),
            self.config.status_poller_interval_secs,
            self.config.stuck_request_timeout_mins,
            self.config.server.max_proof_retries,
            self.config.server.worker_queue,
        );
        let poller_token = poller_cancel.clone();
        let status = tokio::spawn(async move { poller.run(poller_token).await });

        self.supervise_and_shutdown(
            &ready,
            &cancel,
            (&health_cancel, health_task),
            (requester, worker),
            (poller_cancel, status),
            &repo,
        )
        .await
    }

    fn start_rpc_servers(
        &self,
        repo: &ProofRequestRepo,
        (req_srv, req_addr): (Server, SocketAddr),
        (wrk_srv, wrk_addr): (Server, SocketAddr),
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

    fn health_exit_error(res: Result<eyre::Result<()>, JoinError>) -> eyre::Report {
        match res {
            Ok(Ok(())) => eyre!("health HTTP server exited unexpectedly"),
            Ok(Err(err)) => eyre!("health HTTP server failed: {err:#}"),
            Err(err) => eyre!("health HTTP server task panicked: {err}"),
        }
    }

    async fn abort_bounded<T>(handle: JoinHandle<T>) {
        handle.abort();
        let _ = tokio::time::timeout(Self::ABORT_JOIN_TIMEOUT, handle).await;
    }

    async fn supervise_and_shutdown(
        self,
        ready: &AtomicBool,
        cancel: &CancellationToken,
        (health_cancel, mut health_task): (&CancellationToken, JoinHandle<eyre::Result<()>>),
        (requester, worker): (ServerHandle, ServerHandle),
        (poller_cancel, mut status): (CancellationToken, JoinHandle<()>),
        repo: &ProofRequestRepo,
    ) -> eyre::Result<()> {
        if !cancel.is_cancelled() {
            ready.store(true, Ordering::Relaxed);
        }

        let req_stopped = requester.clone().stopped();
        let wrk_stopped = worker.clone().stopped();
        let mut requester = Some(requester);
        let mut worker = Some(worker);

        let (mut outcome, health, mut status) = tokio::select! {
            biased;
            () = cancel.cancelled() => {
                info!("shutdown signal received, draining prover service");
                (Ok(()), Some(health_task), Some(status))
            }
            res = &mut health_task => {
                let err = Self::health_exit_error(res);
                error!(error = %err, "health HTTP server exited unexpectedly; shutting down");
                (Err(err), None, Some(status))
            }
            res = &mut status => {
                let err = match res {
                    Ok(()) => eyre!("status poller exited unexpectedly"),
                    Err(err) => eyre!("status poller task failed: {err}"),
                };
                error!(error = %err, "status poller exited unexpectedly; shutting down");
                (Err(err), Some(health_task), None)
            }
            () = req_stopped => {
                requester = None;
                error!(role = "requester", "JSON-RPC server stopped unexpectedly; shutting down");
                (
                    Err(eyre!("requester RPC server stopped unexpectedly")),
                    Some(health_task),
                    Some(status),
                )
            }
            () = wrk_stopped => {
                worker = None;
                error!(role = "worker", "JSON-RPC server stopped unexpectedly; shutting down");
                (
                    Err(eyre!("worker RPC server stopped unexpectedly")),
                    Some(health_task),
                    Some(status),
                )
            }
        };

        ready.store(false, Ordering::Relaxed);
        poller_cancel.cancel();
        for handle in [&requester, &worker].into_iter().flatten() {
            let _ = handle.stop();
        }

        let mut req_done = requester.is_none();
        let mut wrk_done = worker.is_none();
        let mut poller_res = None;

        let timed_out = tokio::time::timeout(self.drain_timeout, async {
            tokio::join!(
                async {
                    if let Some(handle) = requester {
                        handle.stopped().await;
                        req_done = true;
                    }
                },
                async {
                    if let Some(handle) = worker {
                        handle.stopped().await;
                        wrk_done = true;
                    }
                },
                async {
                    if let Some(handle) = status.as_mut() {
                        poller_res = Some(handle.await);
                    }
                },
            );
        })
        .await
        .is_err();

        if let Some(Err(err)) = &poller_res {
            warn!(error = %err, "status poller task panicked during shutdown");
            outcome = outcome.and(Err(eyre!("status poller task panicked during shutdown: {err}")));
        }
        if timed_out {
            warn!(
                timeout = ?self.drain_timeout,
                requester_rpc_done = req_done,
                worker_rpc_done = wrk_done,
                status_poller_done = status.is_none() || poller_res.is_some(),
                "timed out draining JSON-RPC servers and status poller"
            );
            if poller_res.is_none()
                && let Some(handle) = status
            {
                Self::abort_bounded(handle).await;
            }
            outcome = outcome.and(Err(eyre!(
                "timed out after {:?} draining JSON-RPC servers and status poller",
                self.drain_timeout
            )));
        }

        let finalize_res = self.finalize_shutdown(health_cancel, health, Some(repo)).await;
        outcome.and(finalize_res)
    }

    async fn finalize_shutdown(
        self,
        health_cancel: &CancellationToken,
        mut health_handle: Option<JoinHandle<eyre::Result<()>>>,
        repo: Option<&ProofRequestRepo>,
    ) -> eyre::Result<()> {
        health_cancel.cancel();
        let mut health_res = None;
        let mut pool_done = repo.is_none();

        let timed_out = tokio::time::timeout(self.finalize_timeout, async {
            tokio::join!(
                async {
                    if let Some(handle) = health_handle.as_mut() {
                        health_res = Some(handle.await);
                    }
                },
                async {
                    if let Some(repo) = repo {
                        repo.close().await;
                        pool_done = true;
                    }
                },
            );
        })
        .await
        .is_err();

        let health_outcome = match &health_res {
            Some(Ok(Err(err))) => {
                warn!(error = %err, "health HTTP server exited with error during shutdown");
                Err(eyre!("health HTTP server failed during shutdown: {err:#}"))
            }
            Some(Err(err)) => {
                warn!(error = %err, "health HTTP server task panicked during shutdown");
                Err(eyre!("health HTTP server task panicked during shutdown: {err}"))
            }
            None | Some(Ok(Ok(()))) => Ok(()),
        };

        if timed_out {
            warn!(
                timeout = ?self.finalize_timeout,
                health_server_done = health_handle.is_none() || health_res.is_some(),
                db_pool_closed = pool_done,
                "timed out shutting down health server and closing database pool"
            );
            if health_res.is_none()
                && let Some(handle) = health_handle
            {
                Self::abort_bounded(handle).await;
            }
            return health_outcome.and(Err(eyre!(
                "timed out after {:?} shutting down health server and closing database pool",
                self.finalize_timeout
            )));
        }

        health_outcome
    }
}

#[cfg(test)]
mod tests {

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

    const TEST_TIMEOUT: Duration = Duration::from_millis(50);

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

    fn service_with_timeouts(drain_timeout: Duration, finalize_timeout: Duration) -> ProverService {
        ProverService { config: ephemeral_config(), drain_timeout, finalize_timeout }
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

    async fn bind_health() -> (BoundHealthServer, SocketAddr) {
        let server = HealthServer::bind("127.0.0.1:0".parse().expect("valid loopback addr"))
            .await
            .expect("health server should bind");
        let addr = server.local_addr();
        (server, addr)
    }

    fn blocking_rpc_module(
        method: &'static str,
        entered: Arc<Notify>,
        release: Arc<Notify>,
    ) -> RpcModule<()> {
        let mut module = RpcModule::new(());
        module
            .register_async_method(method, move |_, _, _| {
                let (entered, release) = (Arc::clone(&entered), Arc::clone(&release));
                async move {
                    entered.notify_one();
                    release.notified().await;
                    Ok::<&'static str, jsonrpsee::types::ErrorObjectOwned>("drained")
                }
            })
            .unwrap();
        module
    }

    fn echo_rpc_module() -> RpcModule<()> {
        let mut module = RpcModule::new(());
        module
            .register_method("test_echo", |p, _, _| {
                let len: usize = p.one()?;
                Ok::<String, jsonrpsee::types::ErrorObjectOwned>("x".repeat(len))
            })
            .unwrap();
        module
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
    fn config_validation_rejects_invalid_fields_and_port_conflicts() {
        ephemeral_config().validate().expect("default test config should be valid");

        type MutateConfig = fn(&mut ProverServiceConfig);
        let cases: [(&str, MutateConfig); 11] = [
            ("requester_max_request_body_bytes", |c| c.requester_max_request_body_bytes = 0),
            ("requester_max_response_body_bytes", |c| c.requester_max_response_body_bytes = 0),
            ("worker_max_request_body_bytes", |c| c.worker_max_request_body_bytes = 0),
            ("worker_max_response_body_bytes", |c| c.worker_max_response_body_bytes = 0),
            ("status_poller_interval_secs", |c| c.status_poller_interval_secs = 0),
            ("stuck_request_timeout_mins", |c| c.stuck_request_timeout_mins = 0),
            ("stuck_request_timeout_mins", |c| c.stuck_request_timeout_mins = -5),
            ("default_lock_duration_seconds", |c| {
                c.server.worker.default_lock_duration_seconds = 0
            }),
            ("wildcard v4 conflict", |c| {
                c.health_listen_addr = "0.0.0.0:9000".parse().unwrap();
                c.requester_rpc_listen_addr = "127.0.0.1:9000".parse().unwrap();
            }),
            ("wildcard v6 conflict", |c| {
                c.requester_rpc_listen_addr = "[::]:9000".parse().unwrap();
                c.worker_rpc_listen_addr = "[::1]:9000".parse().unwrap();
            }),
            ("exact address conflict", |c| {
                c.requester_rpc_listen_addr = "127.0.0.1:9001".parse().unwrap();
                c.worker_rpc_listen_addr = "127.0.0.1:9001".parse().unwrap();
            }),
        ];
        for (case, mutate) in cases {
            let mut cfg = ephemeral_config();
            mutate(&mut cfg);
            assert!(cfg.validate().is_err(), "expected validation failure for {case}");
        }

        let mut distinct = ephemeral_config();
        distinct.health_listen_addr = "[::]:9000".parse().unwrap();
        distinct.requester_rpc_listen_addr = "127.0.0.1:9000".parse().unwrap();
        distinct.worker_rpc_listen_addr = "127.0.0.2:9000".parse().unwrap();
        distinct.validate().expect("distinct non-conflicting IPs should be accepted");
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

        assert!(
            ProverService::new(cfg)
                .run(unreachable_db_config(), CancellationToken::new())
                .await
                .is_err(),
            "occupied health port should fail startup"
        );
        drop(occupied);
    }

    #[tokio::test]
    async fn cancel_during_db_init_serves_probes_and_shuts_down_cleanly() {
        let (health_server, health_addr) = bind_health().await;
        let cancel = CancellationToken::new();
        let (started_tx, started_rx) = oneshot::channel();
        let task_cancel = cancel.clone();
        let handle = tokio::spawn(async move {
            ProverService::new(ephemeral_config())
                .run_with_repo_init(
                    health_server,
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
        tokio::time::timeout(Duration::from_secs(5), handle)
            .await
            .unwrap()
            .unwrap()
            .expect("cancelled startup should return Ok");
        assert_closed(&[health_addr]).await;
    }

    #[tokio::test]
    async fn db_init_failure_closes_health_server_and_returns_error() {
        let (health_server, health_addr) = bind_health().await;
        let result = ProverService::new(ephemeral_config())
            .run_with_repo_init(
                health_server,
                async { Err(eyre!("simulated postgres failure")) },
                CancellationToken::new(),
            )
            .await;
        assert!(result.is_err(), "DB init error should propagate");
        assert_closed(&[health_addr]).await;
    }

    #[tokio::test]
    async fn rpc_bind_failure_closes_health_server_and_db_pool() {
        let occupied = TcpListener::bind("127.0.0.1:0").await.expect("bind occupied worker port");
        let mut cfg = ephemeral_config();
        cfg.worker_rpc_listen_addr = occupied.local_addr().expect("read addr");
        let (pool, repo) = lazy_repo();
        let (health_server, health_addr) = bind_health().await;
        let result = ProverService::new(cfg)
            .run_with_repo_init(health_server, async move { Ok(repo) }, CancellationToken::new())
            .await;
        assert!(result.is_err(), "occupied worker port should fail startup");
        assert!(pool.is_closed());
        assert_closed(&[health_addr]).await;
        drop(occupied);
    }

    #[tokio::test]
    async fn full_lifecycle_flips_readiness_and_cleans_up_on_cancel() {
        let (pool, repo) = lazy_repo();
        let (health_server, health_addr) = bind_health().await;
        let cancel = CancellationToken::new();
        let task_cancel = cancel.clone();

        let handle = tokio::spawn(async move {
            ProverService::new(ephemeral_config())
                .run_with_repo_init(health_server, async move { Ok(repo) }, task_cancel)
                .await
        });

        wait_health(health_addr, "/readyz", 200).await;
        assert_eq!(get_status(health_addr, "/healthz").await, 200);
        assert!(!pool.is_closed());

        cancel.cancel();
        tokio::time::timeout(Duration::from_secs(5), handle)
            .await
            .unwrap()
            .unwrap()
            .expect("graceful shutdown should return Ok");
        assert!(pool.is_closed());
        assert_closed(&[health_addr]).await;
    }

    #[tokio::test]
    async fn rpc_servers_enforce_split_apis_asymmetric_limits_and_no_batches() {
        let mut cfg = ephemeral_config();
        cfg.requester_max_request_body_bytes = 512;
        cfg.requester_max_response_body_bytes = 4096;
        cfg.worker_max_request_body_bytes = 4096;
        cfg.worker_max_response_body_bytes = 512;
        let service = ProverService::new(cfg);

        // Split APIs, asymmetric request limits, and disabled batches on production modules.
        let (_pool, repo) = lazy_repo();
        let ((req_srv, req_addr), (wrk_srv, wrk_addr)) = service.bind_rpc_servers().await.unwrap();
        let (req_handle, wrk_handle) =
            service.start_rpc_servers(&repo, (req_srv, req_addr), (wrk_srv, wrk_addr));

        let req_call = r#"{"jsonrpc":"2.0","id":1,"method":"prover_getProof","params":[]}"#;
        let wrk_call = r#"{"jsonrpc":"2.0","id":1,"method":"prover_getNextProof","params":[]}"#;
        assert_ne!(rpc_error_code(&post_rpc(req_addr, req_call).await.1), METHOD_NOT_FOUND_CODE);
        assert_eq!(rpc_error_code(&post_rpc(req_addr, wrk_call).await.1), METHOD_NOT_FOUND_CODE);
        assert_ne!(rpc_error_code(&post_rpc(wrk_addr, wrk_call).await.1), METHOD_NOT_FOUND_CODE);
        assert_eq!(rpc_error_code(&post_rpc(wrk_addr, req_call).await.1), METHOD_NOT_FOUND_CODE);

        let med_req = format!(
            r#"{{"jsonrpc":"2.0","id":1,"method":"prover_getProof","params":["{}"]}}"#,
            "a".repeat(700)
        );
        assert_eq!(post_rpc(req_addr, &med_req).await.0, 413);
        assert_eq!(post_rpc(wrk_addr, &med_req).await.0, 200);

        let batch = format!("[{req_call}]");
        for addr in [req_addr, wrk_addr] {
            let (status, body) = post_rpc(addr, &batch).await;
            assert_eq!(status, 200);
            assert_eq!(rpc_error_code(&body), BATCHES_NOT_SUPPORTED_CODE);
        }

        let _ = req_handle.stop();
        let _ = wrk_handle.stop();
        req_handle.stopped().await;
        wrk_handle.stopped().await;

        // Asymmetric response body limits verified with echo modules on the same bind path.
        let ((req_srv, req_addr), (wrk_srv, wrk_addr)) = service.bind_rpc_servers().await.unwrap();
        let req_handle = req_srv.start(echo_rpc_module());
        let wrk_handle = wrk_srv.start(echo_rpc_module());

        let med_resp = r#"{"jsonrpc":"2.0","id":1,"method":"test_echo","params":[700]}"#;
        let (status, body) = post_rpc(req_addr, med_resp).await;
        assert_eq!(status, 200);
        assert!(body.contains(&"x".repeat(700)));
        assert_eq!(rpc_error_code(&post_rpc(wrk_addr, med_resp).await.1), OVERSIZED_RESPONSE_CODE);

        let _ = req_handle.stop();
        let _ = wrk_handle.stop();
        req_handle.stopped().await;
        wrk_handle.stopped().await;
    }

    struct NotifyOnDrop(Arc<Notify>);
    impl Drop for NotifyOnDrop {
        fn drop(&mut self) {
            self.0.notify_waiters();
        }
    }

    struct SupervisedTest {
        handle: JoinHandle<eyre::Result<()>>,
        ready: Arc<AtomicBool>,
        cancel: CancellationToken,
        pool: PgPool,
        health_addr: Option<SocketAddr>,
        req_addr: SocketAddr,
        wrk_addr: SocketAddr,
        req_handle: ServerHandle,
        wrk_handle: ServerHandle,
    }

    impl SupervisedTest {
        async fn assert_failed_and_cleaned_up(self) {
            self.assert_failed(true).await;
        }

        async fn assert_failed(self, expect_req_closed: bool) {
            let result = tokio::time::timeout(Duration::from_secs(5), self.handle)
                .await
                .expect("service should exit promptly")
                .expect("service task should not panic");
            assert!(result.is_err(), "expected service run to return an error");
            assert!(!self.ready.load(Ordering::Relaxed));
            assert!(self.pool.is_closed());
            let mut addrs = vec![self.wrk_addr];
            if expect_req_closed {
                addrs.push(self.req_addr);
            }
            if let Some(health_addr) = self.health_addr {
                addrs.push(health_addr);
            }
            assert_closed(&addrs).await;
        }
    }

    async fn spawn_supervised(
        service: ProverService,
        req_module: RpcModule<()>,
        custom_health: Option<JoinHandle<eyre::Result<()>>>,
        spawn_poller: impl FnOnce(CancellationToken) -> JoinHandle<()>,
    ) -> SupervisedTest {
        let (pool, repo) = lazy_repo();
        let ((req_srv, req_addr), (wrk_srv, wrk_addr)) = service.bind_rpc_servers().await.unwrap();
        let ready = Arc::new(AtomicBool::new(false));
        let cancel = CancellationToken::new();
        let health_cancel = CancellationToken::new();
        let poller_cancel = CancellationToken::new();

        let (health_addr, health_task) = match custom_health {
            Some(task) => (None, task),
            None => {
                let (server, addr) = bind_health().await;
                let task = tokio::spawn(server.serve(Arc::clone(&ready), health_cancel.clone()));
                (Some(addr), task)
            }
        };
        let req_handle = req_srv.start(req_module);
        let wrk_handle = wrk_srv.start(RpcModule::new(()));
        let req_ctrl = req_handle.clone();
        let wrk_ctrl = wrk_handle.clone();
        let status = spawn_poller(poller_cancel.clone());

        let (task_ready, task_cancel) = (Arc::clone(&ready), cancel.clone());
        let handle = tokio::spawn(async move {
            service
                .supervise_and_shutdown(
                    &task_ready,
                    &task_cancel,
                    (&health_cancel, health_task),
                    (req_handle, wrk_handle),
                    (poller_cancel, status),
                    &repo,
                )
                .await
        });

        SupervisedTest {
            handle,
            ready,
            cancel,
            pool,
            health_addr,
            req_addr,
            wrk_addr,
            req_handle: req_ctrl,
            wrk_handle: wrk_ctrl,
        }
    }

    #[tokio::test]
    async fn shutdown_drains_in_flight_rpc_before_closing_health_and_db() {
        let entered = Arc::new(Notify::new());
        let release = Arc::new(Notify::new());
        let poller_joined = Arc::new(AtomicBool::new(false));
        let pj = Arc::clone(&poller_joined);

        let svc = spawn_supervised(
            ProverService::new(ephemeral_config()),
            blocking_rpc_module("test_slow", Arc::clone(&entered), Arc::clone(&release)),
            None,
            move |pc| {
                tokio::spawn(async move {
                    pc.cancelled().await;
                    pj.store(true, Ordering::SeqCst);
                })
            },
        )
        .await;
        let health_addr = svc.health_addr.unwrap();
        wait_health(health_addr, "/readyz", 200).await;

        let client =
            HttpClientBuilder::default().build(format!("http://{}", svc.req_addr)).unwrap();
        let call =
            tokio::spawn(
                async move { client.request::<String, _>("test_slow", rpc_params![]).await },
            );
        entered.notified().await;

        svc.cancel.cancel();
        wait_health(health_addr, "/readyz", 503).await;
        assert_eq!(get_status(health_addr, "/healthz").await, 200);
        assert!(!svc.handle.is_finished());
        assert!(!svc.pool.is_closed());

        release.notify_one();
        assert_eq!(call.await.unwrap().unwrap(), "drained");
        tokio::time::timeout(Duration::from_secs(5), svc.handle)
            .await
            .unwrap()
            .unwrap()
            .expect("shutdown should drain cleanly");
        assert!(poller_joined.load(Ordering::SeqCst));
        assert!(svc.pool.is_closed());
        assert_closed(&[svc.req_addr, svc.wrk_addr, health_addr]).await;
    }

    #[tokio::test]
    async fn unexpected_poller_exit_fails_service_and_cleans_up() {
        for panics in [false, true] {
            let svc = spawn_supervised(
                ProverService::new(ephemeral_config()),
                RpcModule::new(()),
                None,
                move |_| tokio::spawn(async move { assert!(!panics, "simulated poller panic") }),
            )
            .await;
            svc.assert_failed_and_cleaned_up().await;
        }
    }

    #[tokio::test]
    async fn unexpected_health_exit_fails_service_and_cleans_up() {
        type SpawnHealth = fn() -> JoinHandle<eyre::Result<()>>;
        let health_cases: [SpawnHealth; 3] = [
            || tokio::spawn(async { Ok(()) }),
            || tokio::spawn(async { Err(eyre!("boom")) }),
            || tokio::spawn(async { panic!("simulated health panic") }),
        ];
        for spawn_health in health_cases {
            let svc = spawn_supervised(
                ProverService::new(ephemeral_config()),
                RpcModule::new(()),
                Some(spawn_health()),
                |pc| tokio::spawn(async move { pc.cancelled().await }),
            )
            .await;
            svc.assert_failed_and_cleaned_up().await;
        }
    }

    #[tokio::test]
    async fn unexpected_rpc_server_stop_fails_service_and_cleans_up() {
        for stop_requester in [true, false] {
            let svc = spawn_supervised(
                ProverService::new(ephemeral_config()),
                RpcModule::new(()),
                None,
                |pc| tokio::spawn(async move { pc.cancelled().await }),
            )
            .await;
            wait_health(svc.health_addr.unwrap(), "/readyz", 200).await;
            if stop_requester {
                svc.req_handle.stop().expect("requester server should be running");
            } else {
                svc.wrk_handle.stop().expect("worker server should be running");
            }
            svc.assert_failed_and_cleaned_up().await;
        }
    }

    #[tokio::test]
    async fn poller_panic_during_shutdown_propagates_error() {
        let svc = spawn_supervised(
            ProverService::new(ephemeral_config()),
            RpcModule::new(()),
            None,
            |pc| {
                tokio::spawn(async move {
                    pc.cancelled().await;
                    panic!("simulated shutdown poller panic");
                })
            },
        )
        .await;
        wait_health(svc.health_addr.unwrap(), "/readyz", 200).await;
        svc.cancel.cancel();
        svc.assert_failed_and_cleaned_up().await;
    }

    #[tokio::test]
    async fn health_error_or_panic_during_finalize_propagates_error() {
        type SpawnHealth = fn() -> JoinHandle<eyre::Result<()>>;
        let cases: [SpawnHealth; 2] = [
            || tokio::spawn(async { Err(eyre!("simulated health shutdown error")) }),
            || tokio::spawn(async { panic!("simulated health shutdown panic") }),
        ];
        for spawn_health in cases {
            assert!(
                ProverService::new(ephemeral_config())
                    .finalize_shutdown(&CancellationToken::new(), Some(spawn_health()), None)
                    .await
                    .is_err()
            );
        }
    }

    #[tokio::test]
    async fn hung_poller_times_out_drain_aborts_and_cleans_up() {
        let poller_dropped = Arc::new(AtomicBool::new(false));
        let flag = DropFlag(Arc::clone(&poller_dropped));
        let svc = spawn_supervised(
            service_with_timeouts(TEST_TIMEOUT, ProverService::SHUTDOWN_FINALIZE_TIMEOUT),
            RpcModule::new(()),
            None,
            move |_| {
                tokio::spawn(async move {
                    let _flag = flag;
                    std::future::pending::<()>().await;
                })
            },
        )
        .await;
        wait_health(svc.health_addr.unwrap(), "/readyz", 200).await;
        svc.cancel.cancel();
        svc.assert_failed_and_cleaned_up().await;
        assert!(poller_dropped.load(Ordering::SeqCst));
    }

    #[tokio::test]
    async fn hung_rpc_handler_times_out_drain_and_cleans_up() {
        let entered = Arc::new(Notify::new());
        let release = Arc::new(Notify::new());
        let _release_guard = NotifyOnDrop(Arc::clone(&release));
        let svc = spawn_supervised(
            service_with_timeouts(TEST_TIMEOUT, ProverService::SHUTDOWN_FINALIZE_TIMEOUT),
            blocking_rpc_module("test_hung", Arc::clone(&entered), Arc::clone(&release)),
            None,
            |pc| tokio::spawn(async move { pc.cancelled().await }),
        )
        .await;
        wait_health(svc.health_addr.unwrap(), "/readyz", 200).await;
        let body = r#"{"jsonrpc":"2.0","id":1,"method":"test_hung","params":[]}"#;
        let req = format!(
            "POST / HTTP/1.1\r\nHost: localhost\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        );
        let mut stream = TcpStream::connect(svc.req_addr).await.unwrap();
        stream.write_all(req.as_bytes()).await.unwrap();
        entered.notified().await;

        svc.cancel.cancel();
        svc.assert_failed(false).await;
        drop(stream);
    }

    #[tokio::test]
    async fn hung_health_server_times_out_finalize_aborts_and_closes_db() {
        let (pool, repo) = lazy_repo();
        let health_dropped = Arc::new(AtomicBool::new(false));
        let flag = DropFlag(Arc::clone(&health_dropped));
        let result = service_with_timeouts(ProverService::SHUTDOWN_DRAIN_TIMEOUT, TEST_TIMEOUT)
            .finalize_shutdown(
                &CancellationToken::new(),
                Some(tokio::spawn(async move {
                    let _flag = flag;
                    std::future::pending::<eyre::Result<()>>().await
                })),
                Some(&repo),
            )
            .await;
        assert!(result.is_err());
        assert!(health_dropped.load(Ordering::SeqCst));
        assert!(pool.is_closed());
    }

    #[tokio::test]
    async fn run_migrations_validates_baseline_and_pre_cancel_before_connecting() {
        let err = ProverService::run_migrations(
            unreachable_db_config(),
            Some(0),
            CancellationToken::new(),
        )
        .await
        .expect_err("unknown baseline version should fail before connecting");
        assert!(err.to_string().contains("unknown migration baseline version 0"));

        let cancel = CancellationToken::new();
        cancel.cancel();
        let err = ProverService::run_migrations(unreachable_db_config(), None, cancel)
            .await
            .expect_err("pre-cancelled migration should return an error");
        assert!(err.to_string().contains("cancelled"));
    }

    #[tokio::test]
    async fn run_migrations_cancels_during_connect() {
        let cancel = CancellationToken::new();
        let (started_tx, started_rx) = oneshot::channel();
        let dropped = Arc::new(AtomicBool::new(false));
        let flag = DropFlag(Arc::clone(&dropped));
        let task_cancel = cancel.clone();
        let handle = tokio::spawn(async move {
            ProverService::run_migrations_with(
                task_cancel,
                TEST_TIMEOUT,
                async move {
                    let _flag = flag;
                    let _ = started_tx.send(());
                    std::future::pending::<eyre::Result<()>>().await
                },
                |()| async { Ok(()) },
                |()| async {},
            )
            .await
        });

        started_rx.await.expect("connect future should start");
        cancel.cancel();
        let err = handle.await.unwrap().expect_err("cancelled connect must return an error");
        assert!(err.to_string().contains("cancelled"));
        assert!(dropped.load(Ordering::SeqCst));
    }

    #[tokio::test]
    async fn run_migrations_cancels_during_migrate_and_bounds_pool_close() {
        let cancel = CancellationToken::new();
        let (started_tx, started_rx) = oneshot::channel();
        let migrate_dropped = Arc::new(AtomicBool::new(false));
        let closed = Arc::new(AtomicBool::new(false));
        let migrate_flag = DropFlag(Arc::clone(&migrate_dropped));
        let closed_ref = Arc::clone(&closed);
        let task_cancel = cancel.clone();
        let handle = tokio::spawn(async move {
            ProverService::run_migrations_with(
                task_cancel,
                TEST_TIMEOUT,
                async { Ok(()) },
                move |()| async move {
                    let _flag = migrate_flag;
                    let _ = started_tx.send(());
                    std::future::pending::<eyre::Result<()>>().await
                },
                move |()| async move {
                    closed_ref.store(true, Ordering::SeqCst);
                },
            )
            .await
        });

        started_rx.await.expect("migrate future should start");
        cancel.cancel();
        let err = handle.await.unwrap().expect_err("cancelled migration must return an error");
        assert!(err.to_string().contains("cancelled"));
        assert!(migrate_dropped.load(Ordering::SeqCst));
        assert!(closed.load(Ordering::SeqCst));

        // A slow pool close after migrations have already committed must be bounded by
        // `close_timeout` without turning a completed migration into a failure.
        ProverService::run_migrations_with(
            CancellationToken::new(),
            TEST_TIMEOUT,
            async { Ok(()) },
            |()| async { Ok(()) },
            |()| std::future::pending::<()>(),
        )
        .await
        .expect("committed migration should succeed even if pool close times out");

        // When migration fails and pool close also hangs, the migration error is preserved.
        let err = ProverService::run_migrations_with(
            CancellationToken::new(),
            TEST_TIMEOUT,
            async { Ok(()) },
            |()| async { Err(eyre!("boom")) },
            |()| std::future::pending::<()>(),
        )
        .await
        .expect_err("failed migration should preserve its error when pool close times out");
        assert!(err.to_string().contains("boom"));
    }
}
