//! CLI definition for the prover-service JSON-RPC binary.

use std::{ffi::OsString, net::SocketAddr};

use base_cli_utils::{LogConfig, RuntimeManager, TraceArgs};
use base_prover_service::{
    ProverService, ProverServiceConfig, ServerConfig, WorkerApiConfig, WorkerQueueConfig,
};
use base_prover_service_db::{ClaimProofJob, DatabaseConfig, ProverServiceMigrator};
use base_prover_service_protocol::RpcBodyLimits;
use clap::Parser;
use eyre::eyre;

base_cli_utils::define_log_args!("BASE_PROVER_SERVICE");
base_cli_utils::define_metrics_args!("BASE_PROVER_SERVICE", 7302);
base_cli_utils::define_health_args!("BASE_PROVER_SERVICE", 8080);

/// Prover service binary.
#[derive(Parser)]
#[command(
    author,
    version,
    after_help = "Subcommands:\n  migrate  Apply embedded PostgreSQL migrations and exit (run `base-prover-service migrate --help`)"
)]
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

/// Isolated parser for `base-prover-service migrate`.
#[derive(Parser, Debug)]
#[command(
    name = "base-prover-service migrate",
    bin_name = "base-prover-service migrate",
    about = "Apply embedded PostgreSQL migrations and exit",
    author,
    version
)]
pub(crate) struct MigrateCli {
    /// Record embedded migrations up through this version in `_sqlx_migrations` for an
    /// already-provisioned database, then apply any newer migrations.
    #[arg(long, value_name = "VERSION")]
    baseline: Option<i64>,

    /// Logging arguments.
    #[command(flatten)]
    logging: LogArgs,
}

/// Parsed top-level command dispatch.
pub(crate) enum ParsedCli {
    Serve(Box<Cli>),
    Migrate(Box<MigrateCli>),
}

impl ParsedCli {
    /// Parses CLI arguments and runs the requested command.
    pub(crate) fn run_from_args<I, T>(args: I) -> eyre::Result<()>
    where
        I: IntoIterator<Item = T>,
        T: Into<OsString> + Clone,
    {
        let parsed = match Self::try_parse_dispatch(args) {
            Ok(parsed) => parsed,
            Err(err) => err.exit(),
        };
        match parsed {
            Self::Serve(cli) => cli.run(),
            Self::Migrate(cli) => cli.run(),
        }
    }

    fn try_parse_dispatch<I, T>(args: I) -> Result<Self, clap::Error>
    where
        I: IntoIterator<Item = T>,
        T: Into<OsString> + Clone,
    {
        let raw: Vec<OsString> = args.into_iter().map(Into::into).collect();
        match raw.get(1).and_then(|arg| arg.to_str()) {
            Some("migrate") => {
                let migrate_args = std::iter::once(raw[0].clone()).chain(raw.into_iter().skip(2));
                return Ok(Self::Migrate(Box::new(MigrateCli::try_parse_from(migrate_args)?)));
            }
            Some("help") if raw.len() == 3 && raw[2].to_str() == Some("migrate") => {
                let help_args = [raw[0].clone(), OsString::from("--help")];
                return Ok(Self::Migrate(Box::new(MigrateCli::try_parse_from(help_args)?)));
            }
            Some("help") if raw.len() == 2 => {
                let help_args = [raw[0].clone(), OsString::from("--help")];
                return Ok(Self::Serve(Box::new(Cli::try_parse_from(help_args)?)));
            }
            _ => {}
        }
        Ok(Self::Serve(Box::new(Cli::try_parse_from(raw)?)))
    }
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
}

impl MigrateCli {
    /// Applies embedded database migrations and exits.
    fn run(self) -> eyre::Result<()> {
        if let Some(version) = self.baseline {
            ProverServiceMigrator::validate_baseline_version(version)?;
        }
        let db_config = DatabaseConfig::from_env().map_err(|e| eyre!("{e:#}"))?;
        RuntimeManager::new().run_until_shutdown(move |cancel| async move {
            LogConfig::from(self.logging).init_tracing_subscriber()?;
            ProverService::run_migrations(db_config, self.baseline, cancel).await
        })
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
    fn cli_parses_default_and_custom_health_args() {
        Cli::command().debug_assert();

        let cli = Cli::try_parse_from(["prover-service", "--tracing-otlp-protocol", "http"])
            .expect("default CLI flags should parse");
        let expected_default: SocketAddr = "0.0.0.0:8080".parse().unwrap();
        assert_eq!(cli.health.socket_addr(), expected_default);
        assert_eq!(
            cli.args.service_config(cli.health.socket_addr()).health_listen_addr,
            expected_default
        );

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
        let expected_custom: SocketAddr = "127.0.0.1:18080".parse().unwrap();
        assert_eq!(custom.health.socket_addr(), expected_custom);
        assert_eq!(
            custom.args.service_config(custom.health.socket_addr()).health_listen_addr,
            expected_custom
        );
    }

    #[test]
    fn cli_rejects_health_port_colliding_with_rpc_port() {
        let conflict = Cli::try_parse_from([
            "prover-service",
            "--tracing-otlp-protocol",
            "http",
            "--health.port",
            "9000",
        ])
        .expect("conflicting port flags should parse");
        assert!(
            conflict.args.service_config(conflict.health.socket_addr()).validate().is_err(),
            "health port colliding with requester RPC port should be rejected"
        );
    }

    #[test]
    fn migrate_cli_parses_without_service_args_and_supports_baseline() {
        MigrateCli::command().debug_assert();

        let plain = MigrateCli::try_parse_from(["base-prover-service"])
            .expect("bare migrate invocation should parse");
        assert_eq!(plain.baseline, None);

        let with_baseline = MigrateCli::try_parse_from(["base-prover-service", "--baseline", "19"])
            .expect("migrate --baseline should parse");
        assert_eq!(with_baseline.baseline, Some(19));

        assert!(
            MigrateCli::try_parse_from([
                "base-prover-service",
                "--rpc-listen-addr",
                "127.0.0.1:9000",
            ])
            .is_err(),
            "migrate parser must reject service flags"
        );
    }

    #[test]
    fn migrate_cli_does_not_bind_unrelated_env_vars() {
        let cmd = MigrateCli::command();
        let env_vars: Vec<String> = cmd
            .get_arguments()
            .filter_map(|arg| arg.get_env().and_then(|v| v.to_str()).map(ToString::to_string))
            .collect();
        assert!(!env_vars.is_empty(), "migrate CLI should still bind logging env vars");
        for var in &env_vars {
            assert!(
                var.starts_with("BASE_PROVER_SERVICE_LOG_"),
                "migrate CLI must not bind unrelated env var {var}"
            );
        }
    }

    #[test]
    fn dispatch_routes_migrate_and_help_to_isolated_parser() {
        let parsed =
            ParsedCli::try_parse_dispatch(["base-prover-service", "migrate", "--baseline", "19"])
                .expect("migrate dispatch should parse cleanly");
        match parsed {
            ParsedCli::Migrate(cli) => assert_eq!(cli.baseline, Some(19)),
            ParsedCli::Serve(_) => panic!("expected Migrate dispatch"),
        }

        let help_err = ParsedCli::try_parse_dispatch(["base-prover-service", "help", "migrate"])
            .err()
            .expect("help migrate should exit with DisplayHelp");
        assert_eq!(help_err.kind(), clap::error::ErrorKind::DisplayHelp);
        let migrate_help_err =
            ParsedCli::try_parse_dispatch(["base-prover-service", "migrate", "--help"])
                .err()
                .expect("migrate --help should exit with DisplayHelp");
        let help_text = migrate_help_err.to_string();
        assert_eq!(help_err.to_string(), help_text);
        assert!(
            help_text.contains("Usage: base-prover-service migrate"),
            "unexpected migrate help usage: {help_text}"
        );
        assert!(
            help_text.contains("Apply embedded PostgreSQL migrations and exit"),
            "unexpected migrate help description: {help_text}"
        );

        let top_help_err = ParsedCli::try_parse_dispatch(["base-prover-service", "help"])
            .err()
            .expect("bare help should exit with DisplayHelp");
        assert_eq!(top_help_err.kind(), clap::error::ErrorKind::DisplayHelp);
        let dash_help_err = ParsedCli::try_parse_dispatch(["base-prover-service", "--help"])
            .err()
            .expect("--help should exit with DisplayHelp");
        assert_eq!(top_help_err.to_string(), dash_help_err.to_string());

        assert!(
            ParsedCli::try_parse_dispatch([
                "base-prover-service",
                "--tracing-otlp-protocol",
                "http",
                "-v",
                "migrate",
            ])
            .is_err(),
            "flags before migrate must not silently fall back to non-isolated Cli parsing"
        );
    }
}
