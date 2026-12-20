//! CLI definition for the prover-service JSON-RPC binary.

use std::net::SocketAddr;

use base_cli_utils::{LogConfig, RuntimeManager, TraceArgs};
use base_prover_service::{
    ProverServiceServer, ServerConfig, StatusPoller, WorkerApiConfig, WorkerQueueConfig,
};
use base_prover_service_db::{ClaimProofJob, DatabaseConfig, ProofRequestRepo};
use base_prover_service_protocol::{
    ProverRequesterApiServer, ProverWorkerApiServer, RpcBodyLimits,
};
use clap::Parser;
use eyre::eyre;
use jsonrpsee::server::{BatchRequestConfig, Server, ServerConfig as JsonRpcServerConfig};
use tracing::info;

base_cli_utils::define_log_args!("BASE_PROVER_SERVICE");
base_cli_utils::define_metrics_args!("BASE_PROVER_SERVICE", 7302);

/// Prover service binary.
#[derive(Parser)]
#[command(author, version)]
pub(crate) struct Cli {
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

    /// Maximum JSON-RPC request body size (bytes) for the requester server.
    #[arg(
        long,
        env = "RPC_MAX_REQUEST_BODY_BYTES",
        default_value_t = RpcBodyLimits::DEFAULT_METADATA_MAX_BODY_BYTES,
        value_parser = clap::value_parser!(u32).range(1..)
    )]
    rpc_max_request_body_bytes: u32,

    /// Maximum JSON-RPC response body size (bytes) for the requester server.
    #[arg(
        long,
        env = "RPC_MAX_RESPONSE_BODY_BYTES",
        default_value_t = RpcBodyLimits::DEFAULT_PROOF_MAX_BODY_BYTES,
        value_parser = clap::value_parser!(u32).range(1..)
    )]
    rpc_max_response_body_bytes: u32,

    /// Maximum JSON-RPC request body size (bytes) for the worker server.
    #[arg(
        long,
        env = "WORKER_RPC_MAX_REQUEST_BODY_BYTES",
        default_value_t = RpcBodyLimits::DEFAULT_PROOF_MAX_BODY_BYTES,
        value_parser = clap::value_parser!(u32).range(1..)
    )]
    worker_rpc_max_request_body_bytes: u32,

    /// Maximum JSON-RPC response body size (bytes) for the worker server.
    #[arg(
        long,
        env = "WORKER_RPC_MAX_RESPONSE_BODY_BYTES",
        default_value_t = RpcBodyLimits::DEFAULT_METADATA_MAX_BODY_BYTES,
        value_parser = clap::value_parser!(u32).range(1..)
    )]
    worker_rpc_max_response_body_bytes: u32,
}

impl Cli {
    /// Run the prover service.
    pub(crate) fn run(self) -> eyre::Result<()> {
        let Self { args, logging, metrics, traces } = self;
        base_cli_utils::MetricsConfig::from(metrics).init_with(|| {
            base_cli_utils::register_version_metrics!();
            base_prover_service::ProverMetrics::init();
        })?;
        RuntimeManager::new().run_until_ctrl_c(async move {
            LogConfig::from(logging).init_with_trace_args(&traces, &[])?;
            args.run().await
        })
    }
}

impl ServiceArgs {
    /// Runs the prover service.
    async fn run(self) -> eyre::Result<()> {
        self.validate_config()?;

        info!("initializing database connection");
        let db_config = DatabaseConfig::from_env().map_err(|e| eyre!("{e:#}"))?;
        let pool = db_config.init_pool().await.map_err(|e| eyre!("{e:#}"))?;
        let repo = ProofRequestRepo::new(pool);
        info!("database connection initialized");

        let server_config = ServerConfig {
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
        };

        info!("starting status poller");
        let status_poller = StatusPoller::new(
            repo.clone(),
            self.status_poller_interval_secs,
            self.stuck_request_timeout_mins,
            self.max_proof_retries,
            server_config.worker_queue,
        );
        let mut status_handle = tokio::spawn(async move {
            status_poller.run().await;
        });

        let prover_server = ProverServiceServer::new(repo, server_config);

        let requester_json_rpc_config = self.requester_json_rpc_config();
        let worker_json_rpc_config = self.worker_json_rpc_config();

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
        info!(
            addr = %requester_local_addr,
            max_request_body_bytes = self.rpc_max_request_body_bytes,
            max_response_body_bytes = self.rpc_max_response_body_bytes,
            "starting prover requester JSON-RPC service"
        );
        let requester_server_handle = requester_rpc_server.start(requester_rpc_module);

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
            addr = %worker_local_addr,
            max_request_body_bytes = self.worker_rpc_max_request_body_bytes,
            max_response_body_bytes = self.worker_rpc_max_response_body_bytes,
            "starting prover worker JSON-RPC service"
        );
        let worker_server_handle = worker_rpc_server.start(worker_rpc_module);

        let result: eyre::Result<()> = tokio::select! {
            res = &mut status_handle => match res {
                Ok(()) => Err(eyre!("status poller exited unexpectedly")),
                Err(e) => Err(eyre!("status poller panicked: {e}")),
            },
            () = requester_server_handle.stopped() => {
                Err(eyre!("requester RPC server stopped unexpectedly"))
            },
            () = worker_server_handle.stopped() => {
                Err(eyre!("worker RPC server stopped unexpectedly"))
            },
        };

        status_handle.abort();

        result
    }

    fn requester_json_rpc_config(&self) -> JsonRpcServerConfig {
        JsonRpcServerConfig::builder()
            .max_request_body_size(self.rpc_max_request_body_bytes)
            .max_response_body_size(self.rpc_max_response_body_bytes)
            .set_batch_request_config(BatchRequestConfig::Disabled)
            .build()
    }

    fn worker_json_rpc_config(&self) -> JsonRpcServerConfig {
        JsonRpcServerConfig::builder()
            .max_request_body_size(self.worker_rpc_max_request_body_bytes)
            .max_response_body_size(self.worker_rpc_max_response_body_bytes)
            .set_batch_request_config(BatchRequestConfig::Disabled)
            .build()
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
    use jsonrpsee::{
        RpcModule,
        types::error::{BATCHES_NOT_SUPPORTED_CODE, OVERSIZED_RESPONSE_CODE},
    };
    use tokio::{
        io::{AsyncReadExt, AsyncWriteExt},
        net::TcpStream,
    };

    use super::*;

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
    fn split_rpc_body_limits_have_asymmetric_defaults_and_reject_zero() {
        let args = parse_valid(&[]);
        assert_eq!(args.rpc_max_request_body_bytes, 1024 * 1024);
        assert_eq!(args.rpc_max_response_body_bytes, 32 * 1024 * 1024);
        assert_eq!(args.worker_rpc_max_request_body_bytes, 32 * 1024 * 1024);
        assert_eq!(args.worker_rpc_max_response_body_bytes, 1024 * 1024);

        let custom = parse_valid(&[
            "--rpc-max-request-body-bytes",
            "2048",
            "--rpc-max-response-body-bytes",
            "4096",
            "--worker-rpc-max-request-body-bytes",
            "8192",
            "--worker-rpc-max-response-body-bytes",
            "1024",
        ]);
        assert_eq!(custom.rpc_max_request_body_bytes, 2048);
        assert_eq!(custom.rpc_max_response_body_bytes, 4096);
        assert_eq!(custom.worker_rpc_max_request_body_bytes, 8192);
        assert_eq!(custom.worker_rpc_max_response_body_bytes, 1024);

        for flag in [
            "--rpc-max-request-body-bytes",
            "--rpc-max-response-body-bytes",
            "--worker-rpc-max-request-body-bytes",
            "--worker-rpc-max-response-body-bytes",
        ] {
            assert!(parse(&[flag, "0"]).is_err(), "{flag} should reject zero");
        }
    }

    async fn send_raw_rpc(addr: SocketAddr, body: &str) -> String {
        let mut stream = TcpStream::connect(addr).await.expect("should connect to RPC server");
        let request = format!(
            "POST / HTTP/1.1\r\nHost: {addr}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        );
        stream.write_all(request.as_bytes()).await.expect("should write HTTP request");
        let mut response = String::new();
        stream.read_to_string(&mut response).await.expect("should read HTTP response");
        response
    }

    fn echo_module() -> RpcModule<()> {
        let mut module = RpcModule::new(());
        module
            .register_method("test_echo", |params, _, _| {
                let (resp_len, _payload): (usize, String) = params.parse()?;
                Ok::<String, jsonrpsee::types::ErrorObjectOwned>("x".repeat(resp_len))
            })
            .expect("test_echo method should register");
        module
    }

    #[tokio::test]
    async fn requester_and_worker_servers_enforce_asymmetric_limits_and_disable_batches() {
        let args = parse_valid(&[
            "--rpc-max-request-body-bytes",
            "256",
            "--rpc-max-response-body-bytes",
            "2048",
            "--worker-rpc-max-request-body-bytes",
            "2048",
            "--worker-rpc-max-response-body-bytes",
            "256",
        ]);

        let requester_server = Server::builder()
            .set_config(args.requester_json_rpc_config())
            .build("127.0.0.1:0")
            .await
            .expect("requester server should bind");
        let requester_addr = requester_server.local_addr().expect("requester addr");
        let requester_handle = requester_server.start(echo_module());

        let worker_server = Server::builder()
            .set_config(args.worker_json_rpc_config())
            .build("127.0.0.1:0")
            .await
            .expect("worker server should bind");
        let worker_addr = worker_server.local_addr().expect("worker addr");
        let worker_handle = worker_server.start(echo_module());

        // ~512-byte request body: rejected by requester (256 B cap), accepted by worker (2048 B cap).
        let large_req = format!(
            r#"{{"jsonrpc":"2.0","id":1,"method":"test_echo","params":[1,"{}"]}}"#,
            "a".repeat(512)
        );
        let requester_large_req = send_raw_rpc(requester_addr, &large_req).await;
        assert!(
            requester_large_req.starts_with("HTTP/1.1 413"),
            "requester should reject oversized request: {requester_large_req}"
        );
        let worker_large_req = send_raw_rpc(worker_addr, &large_req).await;
        assert!(
            worker_large_req.starts_with("HTTP/1.1 200")
                && worker_large_req.contains(r#""result":"x""#),
            "worker should accept request within its limit: {worker_large_req}"
        );

        // ~512-byte response body: accepted by requester (2048 B cap), rejected by worker (256 B cap).
        let large_resp_req = r#"{"jsonrpc":"2.0","id":2,"method":"test_echo","params":[512,""]}"#;
        let requester_large_resp = send_raw_rpc(requester_addr, large_resp_req).await;
        assert!(
            requester_large_resp.starts_with("HTTP/1.1 200")
                && requester_large_resp.contains(r#""result":""#),
            "requester should return response within its limit: {requester_large_resp}"
        );
        let worker_large_resp = send_raw_rpc(worker_addr, large_resp_req).await;
        assert!(
            worker_large_resp.contains(&format!(r#""code":{OVERSIZED_RESPONSE_CODE}"#))
                && !worker_large_resp.contains(r#""result""#),
            "worker should reject oversized response: {worker_large_resp}"
        );

        // Batch requests are disabled on both servers.
        let batch_req = r#"[{"jsonrpc":"2.0","id":3,"method":"test_echo","params":[1,""]}]"#;
        for (role, addr) in [("requester", requester_addr), ("worker", worker_addr)] {
            let resp = send_raw_rpc(addr, batch_req).await;
            assert!(
                resp.contains(&format!(r#""code":{BATCHES_NOT_SUPPORTED_CODE}"#))
                    && !resp.contains(r#""result""#),
                "{role} server should reject JSON-RPC batch requests: {resp}"
            );
        }

        requester_handle.stop().expect("requester server should stop");
        worker_handle.stop().expect("worker server should stop");
        requester_handle.stopped().await;
        worker_handle.stopped().await;
    }
}
