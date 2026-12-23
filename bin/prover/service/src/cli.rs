//! CLI definition for the prover-service JSON-RPC binary.

use std::net::{IpAddr, SocketAddr};

use base_cli_utils::{LogConfig, RuntimeManager, TraceArgs};
use base_prover_service::{
    ProverService, ProverServiceConfig, ServerConfig, WorkerApiConfig, WorkerQueueConfig,
};
use base_prover_service_db::{ClaimProofJob, DatabaseConfig};
use base_prover_service_protocol::RpcBodyLimits;
use clap::Parser;
use eyre::eyre;

base_cli_utils::define_log_args!("BASE_PROVER_SERVICE");
base_cli_utils::define_metrics_args!("BASE_PROVER_SERVICE", 7302);
base_cli_utils::define_health_args!("BASE_PROVER_SERVICE", 8080);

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

    /// Health server arguments.
    #[command(flatten)]
    health: HealthArgs,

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
        let service_config = self.args.service_config(self.health.socket_addr());
        service_config.validate()?;

        let metrics_config = base_cli_utils::MetricsConfig::from(self.metrics);
        Self::validate_metrics_addr(&service_config, &metrics_config)?;

        let db_config = DatabaseConfig::from_env().map_err(|e| eyre!("{e:#}"))?;

        RuntimeManager::new().run_until_shutdown(move |cancel| async move {
            LogConfig::from(self.logging).init_with_trace_args(&self.traces, &[])?;
            metrics_config.init_with(|| {
                base_cli_utils::register_version_metrics!();
                base_prover_service::ProverMetrics::init();
            })?;
            ProverService::new(service_config).run(db_config, cancel).await
        })
    }

    fn validate_metrics_addr(
        service_config: &ProverServiceConfig,
        metrics: &base_cli_utils::MetricsConfig,
    ) -> eyre::Result<()> {
        if !metrics.enabled {
            return Ok(());
        }
        let metrics_addr = SocketAddr::new(metrics.addr, metrics.port);
        for (name, addr) in [
            ("health_listen_addr", service_config.health_listen_addr),
            ("requester_rpc_listen_addr", service_config.requester_rpc_listen_addr),
            ("worker_rpc_listen_addr", service_config.worker_rpc_listen_addr),
        ] {
            if Self::listen_addrs_conflict(metrics_addr, addr) {
                eyre::bail!("metrics_listen_addr ({metrics_addr}) conflicts with {name} ({addr})");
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
            (IpAddr::V4(_), IpAddr::V6(_)) | (IpAddr::V6(_), IpAddr::V4(_)) => false,
        }
    }
}

impl ServiceArgs {
    const fn service_config(&self, health_listen_addr: SocketAddr) -> ProverServiceConfig {
        ProverServiceConfig {
            requester_rpc_listen_addr: self.requester_rpc_listen_addr,
            worker_rpc_listen_addr: self.worker_rpc_listen_addr,
            health_listen_addr,
            requester_max_request_body_bytes: self.rpc_max_request_body_bytes,
            requester_max_response_body_bytes: self.rpc_max_response_body_bytes,
            worker_max_request_body_bytes: self.worker_rpc_max_request_body_bytes,
            worker_max_response_body_bytes: self.worker_rpc_max_response_body_bytes,
            status_poller_interval_secs: self.status_poller_interval_secs,
            stuck_request_timeout_mins: self.stuck_request_timeout_mins,
            server: ServerConfig {
                max_proof_retries: self.max_proof_retries,
                worker: WorkerApiConfig {
                    default_lock_duration_seconds: self.worker_default_lock_duration_seconds,
                    max_lock_duration_seconds: self.worker_max_lock_duration_seconds,
                    max_tee_claim_age_seconds: self.worker_max_tee_claim_age_seconds,
                    max_zk_claim_age_seconds: self.worker_max_zk_claim_age_seconds,
                },
                worker_queue: WorkerQueueConfig {
                    reclaim_attempts: self.worker_queue_reclaim_attempts,
                    reaper_batch_size: self.worker_queue_reaper_batch_size,
                    abandon_cooldown_base_seconds: self.worker_queue_abandon_cooldown_base_seconds,
                },
            },
        }
    }
}

#[cfg(test)]
mod tests {
    use clap::CommandFactory as _;

    use super::*;

    fn parse(args: &[&str]) -> Result<ServiceArgs, clap::Error> {
        ServiceArgs::try_parse_from(std::iter::once("prover-service").chain(args.iter().copied()))
    }

    fn parse_valid(args: &[&str]) -> ServiceArgs {
        parse(args).expect("flags should parse")
    }

    fn default_health_addr() -> SocketAddr {
        HealthArgs::default().socket_addr()
    }

    fn validation_error(args: &ServiceArgs) -> String {
        args.service_config(default_health_addr())
            .validate()
            .expect_err("configuration should be rejected")
            .to_string()
    }

    #[test]
    fn validate_config_accepts_defaults() {
        parse_valid(&[])
            .service_config(default_health_addr())
            .validate()
            .expect("default flags should be valid");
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

        args.service_config(default_health_addr())
            .validate()
            .expect("equal bounds should be valid");
    }

    #[test]
    fn validate_config_rejects_default_lock_above_max_lock() {
        let args = parse_valid(&[
            "--worker-default-lock-duration-seconds",
            "3601",
            "--worker-max-lock-duration-seconds",
            "3600",
        ]);

        assert!(validation_error(&args).contains("default lock duration"));
    }

    /// Each claim-age flag paired with the phrase its validation error names.
    const CLAIM_AGE_FLAGS: [(&str, &str); 2] = [
        ("--worker-max-tee-claim-age-seconds", "max TEE claim age"),
        ("--worker-max-zk-claim-age-seconds", "max ZK claim age"),
    ];

    #[test]
    fn parse_rejects_zero_claim_age_flags() {
        for (flag, _) in CLAIM_AGE_FLAGS {
            assert!(parse(&[flag, "0"]).is_err(), "{flag} should reject zero");
        }
    }

    #[test]
    fn validate_config_rejects_max_lock_above_each_claim_age() {
        for (flag, expected) in CLAIM_AGE_FLAGS {
            let args = parse_valid(&["--worker-max-lock-duration-seconds", "7201", flag, "7200"]);

            assert!(validation_error(&args).contains(expected));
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
        let health_addr: SocketAddr = "127.0.0.1:18080".parse().unwrap();
        let cfg = custom.service_config(health_addr);
        assert_eq!(cfg.health_listen_addr, health_addr);
        assert_eq!(cfg.requester_max_request_body_bytes, 2048);
        assert_eq!(cfg.requester_max_response_body_bytes, 4096);
        assert_eq!(cfg.worker_max_request_body_bytes, 8192);
        assert_eq!(cfg.worker_max_response_body_bytes, 1024);

        for flag in [
            "--rpc-max-request-body-bytes",
            "--rpc-max-response-body-bytes",
            "--worker-rpc-max-request-body-bytes",
            "--worker-rpc-max-response-body-bytes",
        ] {
            assert!(parse(&[flag, "0"]).is_err(), "{flag} should reject zero");
        }
    }

    #[test]
    fn cli_parses_default_and_custom_health_args_without_flag_collisions() {
        Cli::command().debug_assert();

        let cli = Cli::try_parse_from(["prover-service", "--tracing-otlp-protocol", "http"])
            .expect("default CLI flags should parse");
        assert_eq!(cli.health.socket_addr(), "0.0.0.0:8080".parse::<SocketAddr>().unwrap());
        let default_cfg = cli.args.service_config(cli.health.socket_addr());
        assert_eq!(default_cfg.health_listen_addr, "0.0.0.0:8080".parse::<SocketAddr>().unwrap());

        let custom = Cli::try_parse_from([
            "prover-service",
            "--tracing-otlp-protocol",
            "http",
            "--health.addr",
            "127.0.0.1",
            "--health.port",
            "18080",
        ])
        .expect("custom health flags should parse on Cli");
        assert_eq!(custom.health.socket_addr(), "127.0.0.1:18080".parse::<SocketAddr>().unwrap());
        let custom_cfg = custom.args.service_config(custom.health.socket_addr());
        assert_eq!(custom_cfg.health_listen_addr, "127.0.0.1:18080".parse::<SocketAddr>().unwrap());

        let conflict = Cli::try_parse_from([
            "prover-service",
            "--tracing-otlp-protocol",
            "http",
            "--health.port",
            "9000",
        ])
        .expect("conflicting port flags should parse");
        let err = conflict
            .args
            .service_config(conflict.health.socket_addr())
            .validate()
            .expect_err("health port colliding with requester RPC port should be rejected");
        assert!(err.to_string().contains("conflicts with"), "got: {err:#}");

        let metrics_disabled = Cli::try_parse_from([
            "prover-service",
            "--tracing-otlp-protocol",
            "http",
            "--metrics.port",
            "9000",
        ])
        .expect("disabled metrics flags should parse");
        let cfg = metrics_disabled.args.service_config(metrics_disabled.health.socket_addr());
        Cli::validate_metrics_addr(
            &cfg,
            &base_cli_utils::MetricsConfig::from(metrics_disabled.metrics),
        )
        .expect("disabled metrics port should not conflict");

        let metrics_conflict = Cli::try_parse_from([
            "prover-service",
            "--tracing-otlp-protocol",
            "http",
            "--metrics.enabled",
            "--metrics.port",
            "9000",
        ])
        .expect("conflicting enabled metrics flags should parse");
        let cfg = metrics_conflict.args.service_config(metrics_conflict.health.socket_addr());
        let err = Cli::validate_metrics_addr(
            &cfg,
            &base_cli_utils::MetricsConfig::from(metrics_conflict.metrics),
        )
        .expect_err("enabled metrics port colliding with requester RPC port should be rejected");
        assert!(err.to_string().contains("metrics_listen_addr"), "got: {err:#}");
    }
}
