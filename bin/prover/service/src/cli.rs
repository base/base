//! CLI definition for the prover-service JSON-RPC binary.

use std::{net::SocketAddr, sync::Arc, time::Duration};

use base_cli_utils::{LogConfig, RuntimeManager, TraceArgs};
use base_prover_service::{
    ProverServiceServer, ServerConfig, StatusPoller, WorkerApiConfig, WorkerQueueConfig,
};
use base_prover_service_db::{ClaimProofJob, DatabaseConfig, ProofRequestRepo};
use base_prover_service_protocol::{ProverRequesterApiServer, ProverWorkerApiServer};
use clap::{Parser, Subcommand};
use eyre::eyre;
use jsonrpsee::server::{Server, ServerConfig as JsonRpcServerConfig};
use sqlx::PgPool;
use tokio::{net::TcpListener, task::JoinHandle};
use tokio_util::sync::CancellationToken;
use tracing::{info, warn};

use crate::health::{PgReadinessProbe, ReadinessState, spawn_health_server};

base_cli_utils::define_log_args!("BASE_PROVER_SERVICE");
base_cli_utils::define_metrics_args!("BASE_PROVER_SERVICE", 7302);

/// Default maximum request body size for the requester RPC server (1 `MiB`).
const DEFAULT_REQUESTER_RPC_MAX_REQUEST_BODY_BYTES: u32 = 1024 * 1024;
/// Default maximum response body size for the requester RPC server (32 `MiB`).
const DEFAULT_REQUESTER_RPC_MAX_RESPONSE_BODY_BYTES: u32 = 32 * 1024 * 1024;
/// Default maximum request body size for the worker RPC server (32 `MiB`).
const DEFAULT_WORKER_RPC_MAX_REQUEST_BODY_BYTES: u32 = 32 * 1024 * 1024;
/// Default maximum response body size for the worker RPC server (1 `MiB`).
const DEFAULT_WORKER_RPC_MAX_RESPONSE_BODY_BYTES: u32 = 1024 * 1024;
/// Maximum time to wait for servers and database connections to drain on shutdown.
const SHUTDOWN_DRAIN_TIMEOUT: Duration = Duration::from_secs(15);

/// Prover service binary.
#[derive(Parser)]
#[command(author, version)]
pub(crate) struct Cli {
    /// Optional subcommand; omitting it runs the prover service.
    #[command(subcommand)]
    command: Option<Command>,

    #[command(flatten)]
    args: ServiceArgs,

    /// Logging arguments.
    #[command(flatten)]
    logging: LogArgs,

    /// Metrics arguments.
    #[command(flatten)]
    metrics: MetricsArgs,

    /// `OpenTelemetry` tracing export configuration.
    #[command(flatten)]
    traces: TraceArgs,
}

/// Optional subcommands for `base-prover-service`.
#[derive(Subcommand, Debug, Clone, Copy, PartialEq, Eq)]
enum Command {
    /// Apply embedded `PostgreSQL` migrations and exit.
    Migrate,
}

/// Prover service for proving Base blocks over JSON-RPC.
#[derive(Parser, Debug)]
struct ServiceArgs {
    #[arg(
        long,
        env = "STATUS_POLLER_INTERVAL_SECS",
        default_value_t = 30,
        value_parser = clap::value_parser!(u64).range(1..)
    )]
    status_poller_interval_secs: u64,

    #[arg(
        long,
        env = "STUCK_REQUEST_TIMEOUT_MINS",
        default_value_t = 10,
        value_parser = clap::value_parser!(i32).range(1..)
    )]
    stuck_request_timeout_mins: i32,

    #[arg(
        long,
        env = "MAX_PROOF_RETRIES",
        default_value_t = 3,
        value_parser = clap::value_parser!(i32).range(0..)
    )]
    max_proof_retries: i32,

    #[arg(
        long,
        env = "WORKER_DEFAULT_LOCK_DURATION_SECONDS",
        default_value_t = 300,
        value_parser = clap::value_parser!(u32).range(1..)
    )]
    worker_default_lock_duration_seconds: u32,

    #[arg(
        long,
        env = "WORKER_MAX_LOCK_DURATION_SECONDS",
        default_value_t = 3600,
        value_parser = clap::value_parser!(u32).range(1..)
    )]
    worker_max_lock_duration_seconds: u32,

    /// Maximum total age of a worker claim on a TEE job. The first heartbeat after a
    /// claim reaches it ends the claim, so a live worker can hold a job up to one
    /// heartbeat interval past it. A worker that stops heartbeating loses the job when
    /// its lease lapses.
    #[arg(
        long,
        env = "WORKER_MAX_TEE_CLAIM_AGE_SECONDS",
        default_value_t = WorkerApiConfig::DEFAULT_MAX_TEE_CLAIM_AGE_SECONDS,
        value_parser = clap::value_parser!(u32).range(1..)
    )]
    worker_max_tee_claim_age_seconds: u32,

    /// Maximum total age of a worker claim on a ZK job, enforced like the TEE cap.
    #[arg(
        long,
        env = "WORKER_MAX_ZK_CLAIM_AGE_SECONDS",
        default_value_t = WorkerApiConfig::DEFAULT_MAX_ZK_CLAIM_AGE_SECONDS,
        value_parser = clap::value_parser!(u32).range(1..)
    )]
    worker_max_zk_claim_age_seconds: u32,

    #[arg(
        long,
        env = "WORKER_QUEUE_RECLAIM_ATTEMPTS",
        default_value_t = 5,
        value_parser = clap::value_parser!(u32).range(1..)
    )]
    worker_queue_reclaim_attempts: u32,

    #[arg(
        long,
        env = "WORKER_QUEUE_REAPER_BATCH_SIZE",
        default_value_t = 100,
        value_parser = clap::value_parser!(u32).range(1..)
    )]
    worker_queue_reaper_batch_size: u32,

    /// Base cooldown before the worker that abandoned a job may claim it again;
    /// doubles with each attempt up to 10 minutes. Other workers can claim the
    /// job immediately. `0` disables the cooldown.
    #[arg(
        long,
        env = "WORKER_QUEUE_ABANDON_COOLDOWN_BASE_SECONDS",
        default_value_t = WorkerQueueConfig::DEFAULT_ABANDON_COOLDOWN_BASE_SECONDS,
        value_parser = clap::value_parser!(u32)
            .range(0..=i64::from(ClaimProofJob::MAX_ABANDON_COOLDOWN_SECONDS))
    )]
    worker_queue_abandon_cooldown_base_seconds: u32,

    #[arg(long = "rpc-listen-addr", env = "RPC_LISTEN_ADDR", default_value = "0.0.0.0:9000")]
    requester_rpc_listen_addr: SocketAddr,

    #[arg(long, env = "WORKER_RPC_LISTEN_ADDR", default_value = "127.0.0.1:9001")]
    worker_rpc_listen_addr: SocketAddr,

    /// Listen address for the internal HTTP health server (`/healthz`, `/readyz`).
    #[arg(long, env = "HEALTH_LISTEN_ADDR", default_value = "127.0.0.1:8080")]
    health_listen_addr: SocketAddr,

    /// Maximum JSON-RPC request body size (bytes) for the requester server.
    #[arg(
        long,
        env = "RPC_MAX_REQUEST_BODY_BYTES",
        default_value_t = DEFAULT_REQUESTER_RPC_MAX_REQUEST_BODY_BYTES,
        value_parser = clap::value_parser!(u32).range(1..)
    )]
    rpc_max_request_body_bytes: u32,

    /// Maximum JSON-RPC response body size (bytes) for the requester server.
    #[arg(
        long,
        env = "RPC_MAX_RESPONSE_BODY_BYTES",
        default_value_t = DEFAULT_REQUESTER_RPC_MAX_RESPONSE_BODY_BYTES,
        value_parser = clap::value_parser!(u32).range(1..)
    )]
    rpc_max_response_body_bytes: u32,

    /// Maximum JSON-RPC request body size (bytes) for the worker server.
    #[arg(
        long,
        env = "WORKER_RPC_MAX_REQUEST_BODY_BYTES",
        default_value_t = DEFAULT_WORKER_RPC_MAX_REQUEST_BODY_BYTES,
        value_parser = clap::value_parser!(u32).range(1..)
    )]
    worker_rpc_max_request_body_bytes: u32,

    /// Maximum JSON-RPC response body size (bytes) for the worker server.
    #[arg(
        long,
        env = "WORKER_RPC_MAX_RESPONSE_BODY_BYTES",
        default_value_t = DEFAULT_WORKER_RPC_MAX_RESPONSE_BODY_BYTES,
        value_parser = clap::value_parser!(u32).range(1..)
    )]
    worker_rpc_max_response_body_bytes: u32,
}

impl Cli {
    /// Run the prover service or an explicit subcommand.
    pub(crate) fn run(self) -> eyre::Result<()> {
        if matches!(self.command, Some(Command::Migrate)) {
            return RuntimeManager::new().run_until_shutdown(move |_cancel| async move {
                LogConfig::from(self.logging).init_with_trace_args(&self.traces, &[])?;
                run_migrations().await
            });
        }

        base_cli_utils::MetricsConfig::from(self.metrics).init_with(|| {
            base_cli_utils::register_version_metrics!();
            base_prover_service::ProverMetrics::init();
        })?;
        RuntimeManager::new().run_until_shutdown(move |cancel| async move {
            LogConfig::from(self.logging).init_with_trace_args(&self.traces, &[])?;
            self.args.run(cancel).await
        })
    }
}

async fn run_migrations() -> eyre::Result<()> {
    let db_config = DatabaseConfig::from_env().map_err(|e| eyre!(e))?;
    let pool = db_config.init_pool().await.map_err(|e| eyre!(e))?;
    let result = DatabaseConfig::run_migrations(&pool).await.map_err(|e| eyre!(e));
    pool.close().await;
    result
}

impl ServiceArgs {
    /// Runs the prover service until `cancel` is triggered or a component exits.
    async fn run(self, cancel: CancellationToken) -> eyre::Result<()> {
        self.validate_config()?;

        info!("initializing database connection");
        let db_config = DatabaseConfig::from_env().map_err(|e| eyre!(e))?;
        let pool = db_config.init_pool().await.map_err(|e| eyre!(e))?;
        let repo = ProofRequestRepo::new(pool.clone());
        info!("database connection initialized");

        let server_config = self.server_config();
        let status_poller = StatusPoller::new(
            repo.clone(),
            self.status_poller_interval_secs,
            self.stuck_request_timeout_mins,
            self.max_proof_retries,
            server_config.worker_queue,
        );
        let prover_server = ProverServiceServer::new(repo, server_config);
        let readiness = ReadinessState::new(Arc::new(PgReadinessProbe::new(pool.clone())));

        self.serve_with_components(prover_server, pool, readiness, cancel, move || {
            info!("starting status poller");
            tokio::spawn(async move {
                status_poller.run().await;
            })
        })
        .await
    }

    const fn server_config(&self) -> ServerConfig {
        ServerConfig {
            max_proof_retries: self.max_proof_retries,
            worker: WorkerApiConfig::new(
                self.worker_default_lock_duration_seconds,
                self.worker_max_lock_duration_seconds,
                self.worker_max_tee_claim_age_seconds,
                self.worker_max_zk_claim_age_seconds,
            ),
            worker_queue: WorkerQueueConfig {
                reclaim_attempts: self.worker_queue_reclaim_attempts,
                reaper_batch_size: self.worker_queue_reaper_batch_size,
                abandon_cooldown_base_seconds: self.worker_queue_abandon_cooldown_base_seconds,
            },
        }
    }

    /// Binds all listeners before spawning tasks, serves traffic until `cancel` or a component
    /// failure, and cleanly drains servers and database connections on exit.
    async fn serve_with_components<F>(
        &self,
        prover_server: ProverServiceServer,
        pool: PgPool,
        readiness: Arc<ReadinessState>,
        cancel: CancellationToken,
        spawn_poller: F,
    ) -> eyre::Result<()>
    where
        F: FnOnce() -> JoinHandle<()>,
    {
        let requester_json_rpc_config = JsonRpcServerConfig::builder()
            .max_request_body_size(self.rpc_max_request_body_bytes)
            .max_response_body_size(self.rpc_max_response_body_bytes)
            .build();
        let worker_json_rpc_config = JsonRpcServerConfig::builder()
            .max_request_body_size(self.worker_rpc_max_request_body_bytes)
            .max_response_body_size(self.worker_rpc_max_response_body_bytes)
            .build();

        // Bind all listeners up front so a bind failure drops earlier listeners without leaving
        // any background server or poller tasks running.
        let health_listener = TcpListener::bind(self.health_listen_addr)
            .await
            .map_err(|e| eyre!("failed to bind health HTTP server: {e}"))?;
        let health_local_addr = health_listener
            .local_addr()
            .map_err(|e| eyre!("failed to read health HTTP server address: {e}"))?;

        let requester_rpc_module = ProverRequesterApiServer::into_rpc(prover_server.clone());
        // SECURITY: This unauthenticated requester API is internal.
        // Deployments must restrict it to trusted clients on a private network.
        let requester_rpc_server = Server::builder()
            .set_config(requester_json_rpc_config)
            .build(self.requester_rpc_listen_addr)
            .await
            .map_err(|e| eyre!("failed to bind requester RPC server: {e}"))?;
        let requester_local_addr = requester_rpc_server
            .local_addr()
            .map_err(|e| eyre!("failed to read requester RPC server address: {e}"))?;

        let worker_rpc_module = ProverWorkerApiServer::into_rpc(prover_server);
        // SECURITY: This unauthenticated worker API is internal.
        // Deployments must restrict it to trusted workers on a private network.
        let worker_rpc_server = Server::builder()
            .set_config(worker_json_rpc_config)
            .build(self.worker_rpc_listen_addr)
            .await
            .map_err(|e| eyre!("failed to bind worker RPC server: {e}"))?;
        let worker_local_addr = worker_rpc_server
            .local_addr()
            .map_err(|e| eyre!("failed to read worker RPC server address: {e}"))?;

        info!(
            addr = %requester_local_addr,
            max_request_body_bytes = self.rpc_max_request_body_bytes,
            max_response_body_bytes = self.rpc_max_response_body_bytes,
            "starting prover requester JSON-RPC service"
        );
        let requester_server_handle = requester_rpc_server.start(requester_rpc_module);
        readiness.set_requester_rpc_bound(true);

        info!(
            addr = %worker_local_addr,
            max_request_body_bytes = self.worker_rpc_max_request_body_bytes,
            max_response_body_bytes = self.worker_rpc_max_response_body_bytes,
            "starting prover worker JSON-RPC service"
        );
        let worker_server_handle = worker_rpc_server.start(worker_rpc_module);
        readiness.set_worker_rpc_bound(true);

        info!(addr = %health_local_addr, "starting prover health HTTP server");
        let health_cancel = CancellationToken::new();
        let mut health_handle =
            spawn_health_server(health_listener, Arc::clone(&readiness), health_cancel.clone());
        let mut status_handle = spawn_poller();

        let mut health_done = false;
        let mut status_done = false;

        let result: eyre::Result<()> = tokio::select! {
            () = cancel.cancelled() => {
                info!("shutdown signal received; draining prover service");
                Ok(())
            }
            res = &mut status_handle => {
                status_done = true;
                match res {
                    Ok(()) => Err(eyre!("status poller exited unexpectedly")),
                    Err(e) => Err(eyre!("status poller panicked: {e}")),
                }
            }
            res = &mut health_handle => {
                health_done = true;
                match res {
                    Ok(Ok(())) => Err(eyre!("health HTTP server exited unexpectedly")),
                    Ok(Err(e)) => Err(e),
                    Err(e) => Err(eyre!("health HTTP server panicked: {e}")),
                }
            }
            () = requester_server_handle.clone().stopped() => {
                Err(eyre!("requester RPC server stopped unexpectedly"))
            }
            () = worker_server_handle.clone().stopped() => {
                Err(eyre!("worker RPC server stopped unexpectedly"))
            }
        };

        // Mark not ready and stop accepting new traffic before draining active connections.
        readiness.mark_not_ready();
        health_cancel.cancel();
        let _ = requester_server_handle.stop();
        let _ = worker_server_handle.stop();

        if tokio::time::timeout(SHUTDOWN_DRAIN_TIMEOUT, async {
            requester_server_handle.stopped().await;
            worker_server_handle.stopped().await;
        })
        .await
        .is_err()
        {
            warn!(
                timeout_secs = SHUTDOWN_DRAIN_TIMEOUT.as_secs(),
                "timed out waiting for JSON-RPC servers to drain"
            );
        }

        if !health_done {
            match tokio::time::timeout(SHUTDOWN_DRAIN_TIMEOUT, &mut health_handle).await {
                Ok(Ok(Ok(()))) => {}
                Ok(Ok(Err(err))) => {
                    warn!(error = %err, "health HTTP server exited with error during shutdown");
                }
                Ok(Err(err)) => {
                    warn!(error = %err, "health HTTP server task panicked during shutdown");
                }
                Err(_) => {
                    warn!(
                        timeout_secs = SHUTDOWN_DRAIN_TIMEOUT.as_secs(),
                        "timed out waiting for health HTTP server to stop; aborting"
                    );
                    health_handle.abort();
                    let _ = health_handle.await;
                }
            }
        }

        // Close the pool before aborting StatusPoller so any in-flight query finishes and
        // releases its connection instead of being aborted mid-query.
        if tokio::time::timeout(SHUTDOWN_DRAIN_TIMEOUT, pool.close()).await.is_err() {
            warn!(
                timeout_secs = SHUTDOWN_DRAIN_TIMEOUT.as_secs(),
                "timed out waiting for database pool to close"
            );
        }

        if !status_done {
            status_handle.abort();
            let _ = status_handle.await;
        }

        result
    }

    fn validate_config(&self) -> eyre::Result<()> {
        if self.worker_default_lock_duration_seconds > self.worker_max_lock_duration_seconds {
            eyre::bail!(
                "WORKER_DEFAULT_LOCK_DURATION_SECONDS must be less than or equal to \
                 WORKER_MAX_LOCK_DURATION_SECONDS"
            );
        }

        if self.worker_max_lock_duration_seconds > self.worker_max_tee_claim_age_seconds {
            eyre::bail!(
                "WORKER_MAX_LOCK_DURATION_SECONDS must be less than or equal to \
                 WORKER_MAX_TEE_CLAIM_AGE_SECONDS"
            );
        }

        if self.worker_max_lock_duration_seconds > self.worker_max_zk_claim_age_seconds {
            eyre::bail!(
                "WORKER_MAX_LOCK_DURATION_SECONDS must be less than or equal to \
                 WORKER_MAX_ZK_CLAIM_AGE_SECONDS"
            );
        }

        info!("configuration validated");
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use std::{
        future::Future,
        pin::Pin,
        sync::atomic::{AtomicBool, Ordering},
    };

    use clap::{CommandFactory, FromArgMatches};
    use sqlx::postgres::PgConnectOptions;

    use super::*;
    use crate::health::DbReadinessProbe;

    struct HealthyDbProbe;

    impl DbReadinessProbe for HealthyDbProbe {
        fn check_db(&self) -> Pin<Box<dyn Future<Output = Result<(), String>> + Send + '_>> {
            Box::pin(async { Ok(()) })
        }
    }

    fn parse_cli(args: &[&str]) -> Result<Cli, clap::Error> {
        // Strip env bindings so ambient shell variables (such as OTEL_EXPORTER_OTLP_PROTOCOL)
        // cannot pollute bare-CLI parsing tests.
        let mut cmd = Cli::command().mut_args(|arg| arg.env(None));
        for sub in cmd.get_subcommands_mut() {
            *sub = std::mem::take(sub).mut_args(|arg| arg.env(None));
        }
        let matches = cmd.try_get_matches_from(
            std::iter::once("base-prover-service").chain(args.iter().copied()),
        )?;
        Cli::from_arg_matches(&matches)
    }

    fn parse(args: &[&str]) -> Result<ServiceArgs, clap::Error> {
        ServiceArgs::try_parse_from(std::iter::once("prover-service").chain(args.iter().copied()))
    }

    fn parse_valid(args: &[&str]) -> ServiceArgs {
        parse(args).expect("flags should parse")
    }

    fn validation_error(args: &ServiceArgs) -> String {
        args.validate_config().expect_err("configuration should be rejected").to_string()
    }

    #[test]
    fn validate_config_accepts_defaults() {
        parse_valid(&[]).validate_config().expect("default flags should be valid");
    }

    #[test]
    fn validate_config_accepts_equal_bounds() {
        let args = parse_valid(&[
            "--worker-default-lock-duration-seconds",
            "600",
            "--worker-max-lock-duration-seconds",
            "600",
            "--worker-max-tee-claim-age-seconds",
            "600",
            "--worker-max-zk-claim-age-seconds",
            "600",
        ]);

        args.validate_config().expect("equal bounds should be valid");
    }

    #[test]
    fn validate_config_rejects_default_lock_above_max_lock() {
        let args = parse_valid(&[
            "--worker-default-lock-duration-seconds",
            "3601",
            "--worker-max-lock-duration-seconds",
            "3600",
        ]);

        assert!(validation_error(&args).contains("WORKER_DEFAULT_LOCK_DURATION_SECONDS"));
    }

    /// Each claim-age flag paired with the env var its validation error names.
    const CLAIM_AGE_FLAGS: [(&str, &str); 2] = [
        ("--worker-max-tee-claim-age-seconds", "WORKER_MAX_TEE_CLAIM_AGE_SECONDS"),
        ("--worker-max-zk-claim-age-seconds", "WORKER_MAX_ZK_CLAIM_AGE_SECONDS"),
    ];

    #[test]
    fn parse_rejects_zero_claim_age_flags() {
        for (flag, _) in CLAIM_AGE_FLAGS {
            assert!(parse(&[flag, "0"]).is_err(), "{flag} should reject zero");
        }
    }

    #[test]
    fn validate_config_rejects_max_lock_above_each_claim_age() {
        for (flag, env) in CLAIM_AGE_FLAGS {
            let args = parse_valid(&["--worker-max-lock-duration-seconds", "7201", flag, "7200"]);

            assert_eq!(
                validation_error(&args),
                format!("WORKER_MAX_LOCK_DURATION_SECONDS must be less than or equal to {env}")
            );
        }
    }

    #[test]
    fn abandon_cooldown_base_defaults_to_thirty_seconds() {
        let args = parse(&[]).expect("defaults should parse");
        assert_eq!(args.worker_queue_abandon_cooldown_base_seconds, 30);
    }

    #[test]
    fn abandon_cooldown_base_accepts_zero_and_cap() {
        let args = parse(&["--worker-queue-abandon-cooldown-base-seconds", "0"])
            .expect("zero disables the cooldown");
        assert_eq!(args.worker_queue_abandon_cooldown_base_seconds, 0);

        let cap = ClaimProofJob::MAX_ABANDON_COOLDOWN_SECONDS;
        let args = parse(&["--worker-queue-abandon-cooldown-base-seconds", &cap.to_string()])
            .expect("the cap is a valid base");
        assert_eq!(args.worker_queue_abandon_cooldown_base_seconds, cap);
    }

    #[test]
    fn abandon_cooldown_base_rejects_values_above_cap() {
        let above_cap = (ClaimProofJob::MAX_ABANDON_COOLDOWN_SECONDS + 1).to_string();
        assert!(parse(&["--worker-queue-abandon-cooldown-base-seconds", &above_cap]).is_err());
    }

    #[test]
    fn cli_defaults_to_serve_and_parses_migrate_subcommand() {
        let serve = parse_cli(&[]).expect("bare invocation should parse");
        assert!(serve.command.is_none());

        let migrate = parse_cli(&["migrate"]).expect("migrate subcommand should parse");
        assert_eq!(migrate.command, Some(Command::Migrate));
    }

    #[test]
    fn split_rpc_body_limits_and_health_addr_have_expected_defaults() {
        let args = parse_valid(&[]);
        assert_eq!(args.health_listen_addr, "127.0.0.1:8080".parse::<SocketAddr>().unwrap());
        assert_eq!(args.rpc_max_request_body_bytes, DEFAULT_REQUESTER_RPC_MAX_REQUEST_BODY_BYTES);
        assert_eq!(args.rpc_max_response_body_bytes, DEFAULT_REQUESTER_RPC_MAX_RESPONSE_BODY_BYTES);
        assert_eq!(
            args.worker_rpc_max_request_body_bytes,
            DEFAULT_WORKER_RPC_MAX_REQUEST_BODY_BYTES
        );
        assert_eq!(
            args.worker_rpc_max_response_body_bytes,
            DEFAULT_WORKER_RPC_MAX_RESPONSE_BODY_BYTES
        );

        assert!(parse(&["--worker-rpc-max-request-body-bytes", "0"]).is_err());
        assert!(parse(&["--worker-rpc-max-response-body-bytes", "0"]).is_err());
    }

    #[tokio::test]
    async fn bind_failure_cleans_up_without_spawning_poller() {
        let occupied = TcpListener::bind("127.0.0.1:0").await.expect("bind occupied port");
        let occupied_addr = occupied.local_addr().expect("read occupied addr");

        let mut args = parse_valid(&[]);
        args.health_listen_addr = "127.0.0.1:0".parse().unwrap();
        args.requester_rpc_listen_addr = "127.0.0.1:0".parse().unwrap();
        args.worker_rpc_listen_addr = occupied_addr;

        let pool = PgPool::connect_lazy_with(PgConnectOptions::new());
        let repo = ProofRequestRepo::new(pool.clone());
        let prover_server = ProverServiceServer::new(repo, args.server_config());
        let readiness = ReadinessState::new(Arc::new(HealthyDbProbe));
        let poller_spawned = Arc::new(AtomicBool::new(false));
        let poller_flag = Arc::clone(&poller_spawned);

        let err = args
            .serve_with_components(
                prover_server,
                pool,
                Arc::clone(&readiness),
                CancellationToken::new(),
                move || {
                    poller_flag.store(true, Ordering::Release);
                    tokio::spawn(std::future::pending())
                },
            )
            .await
            .expect_err("binding to an occupied worker port must fail");

        assert!(err.to_string().contains("failed to bind worker RPC server"), "unexpected: {err}");
        assert!(!poller_spawned.load(Ordering::Acquire), "poller must not spawn when bind fails");
        assert!(!readiness.listeners_bound(), "listeners must not be marked bound on failure");
    }

    #[tokio::test]
    async fn graceful_shutdown_drains_servers_and_closes_pool() {
        let mut args = parse_valid(&[]);
        args.health_listen_addr = "127.0.0.1:0".parse().unwrap();
        args.requester_rpc_listen_addr = "127.0.0.1:0".parse().unwrap();
        args.worker_rpc_listen_addr = "127.0.0.1:0".parse().unwrap();

        let pool = PgPool::connect_lazy_with(PgConnectOptions::new());
        let repo = ProofRequestRepo::new(pool.clone());
        let prover_server = ProverServiceServer::new(repo, args.server_config());
        let readiness = ReadinessState::new(Arc::new(HealthyDbProbe));
        let cancel = CancellationToken::new();

        let task_readiness = Arc::clone(&readiness);
        let task_pool = pool.clone();
        let task_cancel = cancel.clone();
        let server_task = tokio::spawn(async move {
            args.serve_with_components(
                prover_server,
                task_pool,
                task_readiness,
                task_cancel,
                || tokio::spawn(std::future::pending()),
            )
            .await
        });

        tokio::time::timeout(Duration::from_secs(5), async {
            while !readiness.listeners_bound() {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("listeners should become bound");

        cancel.cancel();

        tokio::time::timeout(Duration::from_secs(5), server_task)
            .await
            .expect("service should shut down promptly")
            .expect("service task should not panic")
            .expect("graceful shutdown should return Ok(())");

        assert!(!readiness.listeners_bound(), "readiness must be cleared on shutdown");
        assert!(pool.is_closed(), "database pool must be closed during shutdown");
    }
}
