//! CLI definition for the Nitro TEE prover host binary.

#[cfg(any(target_os = "linux", feature = "local"))]
use std::net::SocketAddr;
#[cfg(any(target_os = "linux", feature = "local"))]
use std::sync::Arc;
#[cfg(any(target_os = "linux", feature = "local"))]
use std::time::Duration;

use alloy_primitives::{Address, B256};
use base_cli_utils::{LogConfig, RuntimeManager, TraceArgs};
#[cfg(any(target_os = "linux", feature = "local"))]
use base_common_chains::rollup_config;
#[cfg(any(target_os = "linux", feature = "local"))]
use base_proof_host::ProverConfig;
#[cfg(any(target_os = "linux", feature = "local"))]
use base_proof_tee_nitro_enclave::EnclaveClient;
#[cfg(feature = "local")]
use base_proof_tee_nitro_enclave::Server as EnclaveServer;
#[cfg(target_os = "linux")]
use base_proof_tee_nitro_enclave::VSOCK_PORT;
#[cfg(any(target_os = "linux", feature = "local"))]
use base_proof_tee_nitro_host::{
    DEFAULT_PROOF_GENERATOR_HEARTBEAT_LOCK_DURATION_SECONDS,
    DEFAULT_PROOF_GENERATOR_MAX_CONSECUTIVE_HEARTBEAT_FAILURES, NitroEnclavePool, NitroHost,
    NitroProverServer, ProofGeneratorHeartbeatConfig, RegistrationChecker,
    RegistrationHealthConfig,
};
#[cfg(any(target_os = "linux", feature = "local"))]
use base_proof_worker::{
    DEFAULT_JOB_DISCOVERY_LOCK_DURATION_SECONDS, DEFAULT_JOB_DISCOVERY_MAX_CONCURRENT_JOBS,
};
#[cfg(any(target_os = "linux", feature = "local"))]
use base_prover_service_client::{ProverServiceClientConfig, ProverWorkerClient};
use clap::{Parser, Subcommand};
#[cfg(any(target_os = "linux", feature = "local"))]
use eyre::eyre;
#[cfg(any(target_os = "linux", feature = "local"))]
use tokio_util::sync::CancellationToken;
#[cfg(any(target_os = "linux", feature = "local"))]
use tracing::info;
use tracing::level_filters::LevelFilter;
#[cfg(feature = "local")]
use tracing::warn;
#[cfg(any(target_os = "linux", feature = "local"))]
use uuid::Uuid;

base_cli_utils::define_log_args!("BASE_PROVER_NITRO_HOST");
base_cli_utils::define_metrics_args!("BASE_PROVER_NITRO_HOST", 7300);

/// Tracing target for Enclave link frame debug logs.
#[cfg(any(target_os = "linux", test))]
const ENCLAVE_TRANSPORT_LOG_TARGET: &str = "base_proof_tee_nitro_enclave::transport";

/// Tracing filter directive that enables Enclave link frame debug logs.
#[cfg(any(target_os = "linux", test))]
const ENCLAVE_TRANSPORT_LOG_DIRECTIVE: &str = "base_proof_tee_nitro_enclave::transport=debug";

/// Nitro TEE prover host binary.
#[derive(Parser)]
#[command(author, version)]
pub(crate) struct Cli {
    #[command(subcommand)]
    command: Command,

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

/// Nitro host subcommands.
#[derive(Subcommand)]
enum Command {
    /// Claim Nitro TEE jobs from prover-service and forward them to the enclave over vsock.
    #[cfg(target_os = "linux")]
    Server(ServerArgs),

    /// Claim Nitro TEE jobs from prover-service using in-process local enclave instances.
    #[cfg(feature = "local")]
    Local(LocalArgs),
}

impl Command {
    /// Returns additional tracing filter directives enabled by the selected subcommand.
    #[cfg_attr(not(target_os = "linux"), allow(clippy::missing_const_for_fn))]
    fn log_directives(
        &self,
        global_level: LevelFilter,
        rust_log: Option<&str>,
    ) -> &'static [&'static str] {
        #[cfg(not(target_os = "linux"))]
        let _ = (global_level, rust_log);
        match self {
            #[cfg(target_os = "linux")]
            Self::Server(args)
                if args.log_enclave_transport
                    && Cli::should_add_enclave_transport_directive(global_level, rust_log) =>
            {
                &[ENCLAVE_TRANSPORT_LOG_DIRECTIVE]
            }
            _ => &[],
        }
    }
}

/// Shared arguments for Nitro proving workers.
#[derive(Parser)]
struct ProverRuntimeArgs {
    /// L1 execution layer RPC URL.
    #[arg(long, env = "L1_ETH_URL")]
    l1_eth_url: String,

    /// L2 execution layer RPC URL.
    #[arg(long, env = "L2_ETH_URL")]
    l2_eth_url: String,

    /// L2 rollup RPC URL.
    #[arg(long, env = "L2_NODE_URL")]
    l2_node_url: String,

    /// L1 beacon API URL.
    #[arg(long, env = "L1_BEACON_URL")]
    l1_beacon_url: String,

    /// L2 chain ID.
    #[arg(long, env = "L2_CHAIN_ID")]
    l2_chain_id: u64,

    /// Enable experimental `debug_executePayload` witness endpoint.
    #[arg(long, env = "ENABLE_EXPERIMENTAL_WITNESS_ENDPOINT")]
    enable_experimental_witness_endpoint: bool,

    /// `TEEProverRegistry` contract address on L1. Proving and routing require
    /// current onchain signer validity. `/healthz` latches healthy on a valid
    /// signer or a registered image matching `--tee-pending-image-hash`.
    #[arg(long, env = "TEE_PROVER_REGISTRY_ADDRESS")]
    tee_prover_registry_address: Option<Address>,

    /// Next image's `keccak256(PCR0)`, matching `AggregateVerifier.TEE_IMAGE_HASH`.
    /// Nonzero; accepts pre-registered signers for health only, not proving or routing.
    #[arg(
        long,
        env = "TEE_PENDING_IMAGE_HASH",
        requires = "tee_prover_registry_address",
        value_parser = Self::parse_pending_image_hash
    )]
    tee_pending_image_hash: Option<B256>,
}

impl ProverRuntimeArgs {
    fn parse_pending_image_hash(value: &str) -> Result<B256, String> {
        let hash = value.parse::<B256>().map_err(|error| error.to_string())?;
        if hash.is_zero() {
            return Err("pending TEE image hash must be nonzero".into());
        }
        Ok(hash)
    }
}

#[cfg(any(target_os = "linux", feature = "local"))]
impl ProverRuntimeArgs {
    fn registration_health_config(&self) -> Option<RegistrationHealthConfig> {
        self.tee_prover_registry_address.map(|address| RegistrationHealthConfig {
            registry_address: address,
            l1_rpc_url: self.l1_eth_url.clone(),
            pending_image_hash: self.tee_pending_image_hash,
        })
    }

    fn prover_config(self) -> eyre::Result<ProverConfig> {
        let rollup_config = rollup_config!(self.l2_chain_id)
            .ok_or_else(|| eyre!("unknown L2 chain ID: {}", self.l2_chain_id))?;

        let l1_config = base_common_chains::L1_CONFIGS
            .get(&rollup_config.l1_chain_id)
            .ok_or_else(|| eyre!("unknown L1 chain ID: {}", rollup_config.l1_chain_id))?
            .clone();

        Ok(ProverConfig {
            l1_eth_url: self.l1_eth_url,
            l2_eth_url: self.l2_eth_url,
            l2_node_url: self.l2_node_url,
            l1_beacon_url: self.l1_beacon_url,
            l2_chain_id: self.l2_chain_id,
            rollup_config,
            l1_config,
            enable_experimental_witness_endpoint: self.enable_experimental_witness_endpoint,
        })
    }
}

/// Arguments for the worker `server` subcommand.
#[cfg(target_os = "linux")]
#[derive(Parser)]
struct ServerArgs {
    #[command(flatten)]
    runtime: ProverRuntimeArgs,

    #[command(flatten)]
    worker: WorkerArgs,

    /// Socket address for the registrar-facing signer JSON-RPC API.
    #[arg(long, env = "LISTEN_ADDR", default_value = "0.0.0.0:8000")]
    listen_addr: SocketAddr,

    /// Vsock CID(s) of the enclave(s), comma-separated for multi-enclave mode.
    #[arg(long, env = "VSOCK_CID", value_delimiter = ',')]
    vsock_cid: Vec<u32>,

    /// Enable debug logging for Enclave link frames on the host.
    #[arg(
        long,
        env = "LOG_ENCLAVE_TRANSPORT",
        action = clap::ArgAction::SetTrue,
        value_parser = Cli::parse_bool_flag,
    )]
    log_enclave_transport: bool,
}

/// Arguments for claiming and generating Nitro proof jobs.
#[cfg(any(target_os = "linux", feature = "local"))]
#[derive(Parser)]
struct WorkerArgs {
    /// Prover-service JSON-RPC endpoint.
    #[arg(long, env = "PROVER_SERVICE_ENDPOINT")]
    prover_service_endpoint: String,

    /// Prover-service JSON-RPC request timeout in seconds.
    #[arg(long, env = "PROVER_SERVICE_REQUEST_TIMEOUT_SECS", default_value_t = 60)]
    prover_service_request_timeout_secs: u64,

    /// Delay after an empty or failed discovery attempt, in milliseconds.
    #[arg(long, env = "JOB_DISCOVERY_POLL_INTERVAL_MS", default_value_t = 5_000)]
    job_discovery_poll_interval_ms: u64,

    /// Requested claim lock duration in seconds. Zero uses the server default.
    #[arg(
        long,
        env = "JOB_DISCOVERY_LOCK_DURATION_SECONDS",
        default_value_t = DEFAULT_JOB_DISCOVERY_LOCK_DURATION_SECONDS
    )]
    job_discovery_lock_duration_seconds: u32,

    /// Maximum number of claimed proof jobs generated concurrently.
    #[arg(
        long,
        env = "JOB_DISCOVERY_MAX_CONCURRENT_JOBS",
        default_value_t = DEFAULT_JOB_DISCOVERY_MAX_CONCURRENT_JOBS
    )]
    job_discovery_max_concurrent_jobs: usize,

    /// Delay between worker API heartbeats while an enclave proof is being generated.
    #[arg(long, env = "PROOF_GENERATOR_HEARTBEAT_INTERVAL_SECS", default_value_t = 30)]
    proof_generator_heartbeat_interval_secs: u64,

    /// Requested heartbeat lock duration in seconds. Zero uses the server default.
    #[arg(
        long,
        env = "PROOF_GENERATOR_HEARTBEAT_LOCK_DURATION_SECONDS",
        default_value_t = DEFAULT_PROOF_GENERATOR_HEARTBEAT_LOCK_DURATION_SECONDS
    )]
    proof_generator_heartbeat_lock_duration_seconds: u32,

    /// Maximum consecutive retryable heartbeat failures before aborting generation.
    #[arg(
        long,
        env = "PROOF_GENERATOR_MAX_CONSECUTIVE_HEARTBEAT_FAILURES",
        default_value_t = DEFAULT_PROOF_GENERATOR_MAX_CONSECUTIVE_HEARTBEAT_FAILURES
    )]
    proof_generator_max_consecutive_heartbeat_failures: u32,
}

impl Cli {
    /// Run the selected worker subcommand.
    pub(crate) fn run(self) -> eyre::Result<()> {
        let Self { command, logging, metrics, traces } = self;
        base_cli_utils::MetricsConfig::from(metrics).init_with(|| {
            base_cli_utils::register_version_metrics!();
        })?;

        RuntimeManager::new().with_thread_stack_size(8 * 1024 * 1024).run_until_shutdown(
            |cancel| async move {
                let log_config = LogConfig::from(logging);
                let rust_log = std::env::var("RUST_LOG").ok();
                let directives =
                    command.log_directives(log_config.global_level, rust_log.as_deref());
                log_config.init_with_trace_args(&traces, directives)?;
                #[cfg(not(any(target_os = "linux", feature = "local")))]
                let _ = cancel;

                match command {
                    #[cfg(target_os = "linux")]
                    Command::Server(args) => args.run(cancel).await,
                    #[cfg(feature = "local")]
                    Command::Local(args) => args.run(cancel).await,
                }
            },
        )
    }
}

#[cfg(any(target_os = "linux", test))]
impl Cli {
    fn parse_bool_flag(value: &str) -> Result<bool, String> {
        match value.trim().to_ascii_lowercase().as_str() {
            "" | "false" | "0" | "no" | "off" => Ok(false),
            "true" | "1" | "yes" | "on" => Ok(true),
            _ => Err(format!(
                "invalid boolean value '{value}': expected true/false, 1/0, yes/no, on/off, or empty"
            )),
        }
    }

    /// Returns `true` when [`ENCLAVE_TRANSPORT_LOG_DIRECTIVE`] should be appended for
    /// `--log-enclave-transport` without overriding an explicit `RUST_LOG` directive for
    /// the transport target or capping an already `debug`/`trace` filter.
    fn should_add_enclave_transport_directive(
        global_level: LevelFilter,
        rust_log: Option<&str>,
    ) -> bool {
        let mut has_valid_directive = false;
        let mut best_match: Option<(usize, LevelFilter)> = None;
        let mut record_prefix = |target: &str, level: LevelFilter| {
            if ENCLAVE_TRANSPORT_LOG_TARGET.starts_with(target)
                && best_match.is_none_or(|(len, _)| target.len() >= len)
            {
                best_match = Some((target.len(), level));
            }
        };

        if let Some(spec) = rust_log {
            for raw in spec.split(',') {
                let entry = raw.trim();
                if entry.is_empty() {
                    continue;
                }
                if let Some((target, level_str)) = entry.rsplit_once('=') {
                    let Ok(level) = level_str.parse::<LevelFilter>() else {
                        continue;
                    };
                    if target.is_empty() {
                        continue;
                    }
                    has_valid_directive = true;
                    if target.contains('[') {
                        continue;
                    }
                    if target == ENCLAVE_TRANSPORT_LOG_TARGET {
                        return false;
                    }
                    record_prefix(target, level);
                } else if let Ok(level) = entry.parse::<LevelFilter>() {
                    has_valid_directive = true;
                    record_prefix("", level);
                } else if entry.contains('[') {
                    has_valid_directive = true;
                } else if Self::is_valid_target_directive(entry) {
                    has_valid_directive = true;
                    if entry == ENCLAVE_TRANSPORT_LOG_TARGET {
                        return false;
                    }
                    record_prefix(entry, LevelFilter::TRACE);
                }
            }
        }

        let effective = if has_valid_directive {
            best_match.map_or(LevelFilter::OFF, |(_, level)| level)
        } else {
            global_level
        };

        effective < LevelFilter::DEBUG
    }

    fn is_valid_target_directive(entry: &str) -> bool {
        !entry.is_empty()
            && entry.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b':' | b'-'))
    }
}

#[cfg(target_os = "linux")]
impl ServerArgs {
    async fn run(self, cancel: CancellationToken) -> eyre::Result<()> {
        if self.vsock_cid.is_empty() {
            return Err(eyre!("at least one --vsock-cid is required"));
        }
        let enclave_clients = vsock_enclave_clients(&self.vsock_cid);

        info!(cids = ?self.vsock_cid, "configured vsock CIDs");
        run_worker(
            self.runtime,
            self.worker,
            enclave_clients,
            WorkerTransportMode::Vsock,
            Some(self.listen_addr),
            cancel,
        )
        .await
    }
}

/// Arguments for the worker `local` subcommand.
#[cfg(feature = "local")]
#[derive(Parser)]
struct LocalArgs {
    #[command(flatten)]
    runtime: ProverRuntimeArgs,

    #[command(flatten)]
    worker: WorkerArgs,

    /// Number of local enclave instances to run (minimum 1).
    #[arg(long, env = "LOCAL_ENCLAVE_COUNT", default_value = "1")]
    local_enclave_count: usize,
}

#[cfg(feature = "local")]
impl LocalArgs {
    async fn run(self, cancel: CancellationToken) -> eyre::Result<()> {
        if self.local_enclave_count == 0 {
            return Err(eyre!("--local-enclave-count must be at least 1"));
        }

        let enclave_clients = local_enclave_clients(self.local_enclave_count)?;
        run_worker(
            self.runtime,
            self.worker,
            enclave_clients,
            WorkerTransportMode::Local,
            None,
            cancel,
        )
        .await
    }
}

#[cfg(feature = "local")]
fn local_enclave_clients(count: usize) -> eyre::Result<Vec<Arc<EnclaveClient>>> {
    (0..count)
        .map(|_| {
            let server = Arc::new(EnclaveServer::new_local()?);
            Ok(Arc::new(EnclaveClient::in_process(server)))
        })
        .collect::<eyre::Result<Vec<_>>>()
}

#[cfg(target_os = "linux")]
fn vsock_enclave_clients(cids: &[u32]) -> Vec<Arc<EnclaveClient>> {
    cids.iter().map(|&cid| Arc::new(EnclaveClient::vsock(cid, VSOCK_PORT))).collect()
}

#[cfg(any(target_os = "linux", feature = "local"))]
async fn run_worker(
    runtime: ProverRuntimeArgs,
    worker: WorkerArgs,
    enclave_clients: Vec<Arc<EnclaveClient>>,
    transport_mode: WorkerTransportMode,
    registrar_listen_addr: Option<SocketAddr>,
    cancel: CancellationToken,
) -> eyre::Result<()> {
    let registration_health = runtime.registration_health_config();
    let registry_configured = registration_health.is_some();
    let config = runtime.prover_config()?;

    if enclave_clients.is_empty() {
        return Err(eyre!("at least one enclave client is required"));
    }
    let enclave_count = enclave_clients.len();
    if enclave_count > 1 && !registry_configured {
        match transport_mode {
            #[cfg(target_os = "linux")]
            WorkerTransportMode::Vsock => {
                return Err(eyre!(
                    "multi-CID requires --tee-prover-registry-address for onchain routing"
                ));
            }
            #[cfg(feature = "local")]
            WorkerTransportMode::Local => {
                warn!(
                    count = enclave_count,
                    "multiple local enclaves without registry; all signers are eligible for routing"
                );
            }
        }
    }

    let mut pool = NitroEnclavePool::new_multi(config, enclave_clients);
    let registration_checker = if let Some(registration_health) = &registration_health {
        Some(Arc::new(
            RegistrationChecker::from_health_config(pool.enclave_clients(), registration_health)
                .map_err(|e| eyre!("registration checker init failed: {e}"))?,
        ))
    } else {
        None
    };
    if let Some(checker) = &registration_checker {
        pool = pool
            .with_registration_checker(Arc::clone(checker))
            .map_err(|e| eyre!("registration checker init failed: {e}"))?;
    }
    let registrar_enclave_clients = pool.enclave_clients();

    let prover_service = ProverServiceClientConfig::new(worker.prover_service_endpoint.clone())
        .with_request_timeout(Duration::from_secs(worker.prover_service_request_timeout_secs));

    let client = ProverWorkerClient::connect(&prover_service)?;
    let heartbeat = ProofGeneratorHeartbeatConfig::with_max_consecutive_failures(
        Duration::from_secs(worker.proof_generator_heartbeat_interval_secs),
        worker.proof_generator_heartbeat_lock_duration_seconds,
        worker.proof_generator_max_consecutive_heartbeat_failures,
    );
    let worker_id = format!("nitro-host-{}", Uuid::new_v4());
    let host = NitroHost::new(client, Arc::new(pool), worker_id.clone(), heartbeat)
        .with_poll_interval(Duration::from_millis(worker.job_discovery_poll_interval_ms))
        .with_lock_duration_seconds(worker.job_discovery_lock_duration_seconds)
        .with_max_concurrent_jobs(worker.job_discovery_max_concurrent_jobs);
    let registrar_handle = if let Some(addr) = registrar_listen_addr {
        Some(
            NitroProverServer::run_registrar_rpc_server(
                addr,
                registrar_enclave_clients,
                registration_checker,
            )
            .await?,
        )
    } else {
        None
    };

    match transport_mode {
        #[cfg(target_os = "linux")]
        WorkerTransportMode::Vsock => {
            info!(
                worker_id = %worker_id,
                prover_service_endpoint = %worker.prover_service_endpoint,
                enclave_count,
                "starting nitro prover host worker"
            );
        }
        #[cfg(feature = "local")]
        WorkerTransportMode::Local => {
            info!(
                worker_id = %worker_id,
                prover_service_endpoint = %worker.prover_service_endpoint,
                enclave_count,
                "starting nitro prover host worker (local mode)"
            );
        }
    }
    host.run_until_cancelled(cancel).await;
    if let Some(handle) = registrar_handle {
        let _ = handle.stop();
        handle.stopped().await;
    }
    Ok(())
}

#[cfg(any(target_os = "linux", feature = "local"))]
#[derive(Clone, Copy)]
enum WorkerTransportMode {
    #[cfg(target_os = "linux")]
    Vsock,
    #[cfg(feature = "local")]
    Local,
}

#[cfg(test)]
mod tests {
    use std::{
        io::{self, Write},
        sync::{Arc, Mutex},
    };

    use tracing_subscriber::{EnvFilter, layer::SubscriberExt};

    use super::*;

    #[derive(Debug, Clone, Default)]
    struct LogWriter(Arc<Mutex<Vec<u8>>>);

    impl Write for LogWriter {
        fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
            self.0.lock().unwrap().write(bytes)
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    fn capture_with_filter(
        global_level: LevelFilter,
        rust_log: Option<&str>,
        enable_transport_flag: bool,
    ) -> String {
        let output = Arc::new(Mutex::new(Vec::new()));
        let writer = LogWriter(Arc::clone(&output));
        let mut filter = EnvFilter::builder()
            .with_default_directive(global_level.into())
            .parse_lossy(rust_log.unwrap_or(""));
        if enable_transport_flag
            && Cli::should_add_enclave_transport_directive(global_level, rust_log)
        {
            filter = filter
                .add_directive(ENCLAVE_TRANSPORT_LOG_DIRECTIVE.parse().expect("valid directive"));
        }
        let subscriber = tracing_subscriber::registry().with(filter).with(
            tracing_subscriber::fmt::layer()
                .without_time()
                .with_ansi(false)
                .with_writer(move || writer.clone()),
        );
        tracing::subscriber::with_default(subscriber, || {
            tracing::callsite::rebuild_interest_cache();
            tracing::trace!(target: "base_proof_tee_nitro_enclave::transport", "transport trace");
            tracing::debug!(target: "base_proof_tee_nitro_enclave::transport", "frame write start");
            tracing::debug!(target: "base_proof_tee_nitro_host", "unrelated host debug");
        });
        String::from_utf8(output.lock().unwrap().clone()).unwrap()
    }

    fn runtime_args(extra: &[&str]) -> Vec<String> {
        [
            "nitro-host",
            "--l1-eth-url",
            "http://localhost:8545",
            "--l2-eth-url",
            "http://localhost:9545",
            "--l2-node-url",
            "http://localhost:7545",
            "--l1-beacon-url",
            "http://localhost:5052",
            "--l2-chain-id",
            "8453",
        ]
        .into_iter()
        .chain(extra.iter().copied())
        .map(str::to_owned)
        .collect()
    }

    #[test]
    fn enclave_transport_directive_respects_rust_log_and_trace_verbosity() {
        let default_logs = capture_with_filter(LevelFilter::INFO, None, false);
        assert!(!default_logs.contains("frame write start"), "{default_logs}");
        assert!(!default_logs.contains("unrelated host debug"), "{default_logs}");

        let enabled_logs = capture_with_filter(LevelFilter::INFO, None, true);
        assert!(enabled_logs.contains("frame write start"), "{enabled_logs}");
        assert!(!enabled_logs.contains("transport trace"), "{enabled_logs}");
        assert!(!enabled_logs.contains("unrelated host debug"), "{enabled_logs}");

        // Explicit RUST_LOG for the transport target takes precedence over the flag.
        let explicit_off = capture_with_filter(
            LevelFilter::INFO,
            Some("info,base_proof_tee_nitro_enclave::transport=off"),
            true,
        );
        assert!(!explicit_off.contains("frame write start"), "{explicit_off}");

        let explicit_warn = capture_with_filter(
            LevelFilter::INFO,
            Some("info,base_proof_tee_nitro_enclave::transport=warn"),
            true,
        );
        assert!(!explicit_warn.contains("frame write start"), "{explicit_warn}");

        let explicit_trace = capture_with_filter(
            LevelFilter::INFO,
            Some("info,base_proof_tee_nitro_enclave::transport=trace"),
            true,
        );
        assert!(explicit_trace.contains("transport trace"), "{explicit_trace}");
        assert!(explicit_trace.contains("frame write start"), "{explicit_trace}");

        let explicit_bare_target = capture_with_filter(
            LevelFilter::INFO,
            Some("info,base_proof_tee_nitro_enclave::transport"),
            true,
        );
        assert!(explicit_bare_target.contains("transport trace"), "{explicit_bare_target}");

        // Broader trace settings (verbosity -vvvvv, RUST_LOG=trace, or parent crate=trace)
        // are not capped down to debug when the flag is enabled.
        let verbosity_trace = capture_with_filter(LevelFilter::TRACE, None, true);
        assert!(verbosity_trace.contains("transport trace"), "{verbosity_trace}");

        let global_trace = capture_with_filter(LevelFilter::INFO, Some("trace"), true);
        assert!(global_trace.contains("transport trace"), "{global_trace}");

        let parent_trace = capture_with_filter(
            LevelFilter::INFO,
            Some("info,base_proof_tee_nitro_enclave=trace"),
            true,
        );
        assert!(parent_trace.contains("transport trace"), "{parent_trace}");

        let prefix_trace =
            capture_with_filter(LevelFilter::INFO, Some("info,base_proof_tee=trace"), true);
        assert!(prefix_trace.contains("transport trace"), "{prefix_trace}");

        let reversed_prefix_trace =
            capture_with_filter(LevelFilter::INFO, Some("base_proof_tee=trace,info"), true);
        assert!(reversed_prefix_trace.contains("transport trace"), "{reversed_prefix_trace}");

        let narrower_warn_overrides_prefix_trace = capture_with_filter(
            LevelFilter::INFO,
            Some("info,base_proof_tee=trace,base_proof_tee_nitro_enclave=warn"),
            true,
        );
        assert!(
            narrower_warn_overrides_prefix_trace.contains("frame write start"),
            "{narrower_warn_overrides_prefix_trace}"
        );

        // Parent crate set quieter than debug still gets transport=debug when the flag is set.
        let parent_warn = capture_with_filter(
            LevelFilter::INFO,
            Some("info,base_proof_tee_nitro_enclave=warn"),
            true,
        );
        assert!(parent_warn.contains("frame write start"), "{parent_warn}");

        // Unrelated RUST_LOG directive replaces the TRACE default with OFF for other targets,
        // so the flag still needs to enable transport=debug.
        let unrelated_rust_log =
            capture_with_filter(LevelFilter::TRACE, Some("other_crate=warn"), true);
        assert!(unrelated_rust_log.contains("frame write start"), "{unrelated_rust_log}");
    }

    #[test]
    fn parse_bool_flag_accepts_empty_and_boolish_values_and_rejects_typos() {
        use clap::CommandFactory;

        #[derive(Parser)]
        struct FlagProbe {
            #[arg(long, action = clap::ArgAction::SetTrue, value_parser = Cli::parse_bool_flag)]
            log_enclave_transport: bool,
        }

        assert!(!FlagProbe::try_parse_from(["probe"]).unwrap().log_enclave_transport);
        assert!(
            FlagProbe::try_parse_from(["probe", "--log-enclave-transport"])
                .unwrap()
                .log_enclave_transport
        );
        assert!(FlagProbe::try_parse_from(["probe", "--log-enclave-transport", "true"]).is_err());

        let parse_value = |raw: &'static str| {
            FlagProbe::command()
                .mut_arg("log_enclave_transport", |arg| arg.default_value(raw))
                .try_get_matches_from(["probe"])
                .map(|matches| matches.get_flag("log_enclave_transport"))
        };

        for falsy in ["", "  ", "false", "FALSE", "0", "no", "NO", "off", "OFF"] {
            assert!(!parse_value(falsy).unwrap(), "expected false for {falsy:?}");
        }
        for truthy in ["true", "TRUE", "1", "yes", "YES", "on", "ON", " true "] {
            assert!(parse_value(truthy).unwrap(), "expected true for {truthy:?}");
        }
        for invalid in ["flase", "ture", "2", "maybe"] {
            let err = parse_value(invalid).expect_err(&format!("expected error for {invalid:?}"));
            assert_eq!(err.kind(), clap::error::ErrorKind::ValueValidation, "invalid={invalid:?}");
        }
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn enclave_transport_logging_is_opt_in() {
        use clap::CommandFactory;

        let parse = |extra: &[&str]| {
            Cli::try_parse_from(
                ["nitro-host", "server", "--prover-service-endpoint", "http://localhost:8080"]
                    .into_iter()
                    .map(str::to_owned)
                    .chain(runtime_args(extra).into_iter().skip(1)),
            )
            .unwrap()
        };
        let default = parse(&[]);
        let enabled = parse(&["--log-enclave-transport"]);
        assert!(default.command.log_directives(LevelFilter::INFO, None).is_empty());
        assert_eq!(
            enabled.command.log_directives(LevelFilter::INFO, None),
            &[ENCLAVE_TRANSPORT_LOG_DIRECTIVE]
        );
        assert!(enabled.command.log_directives(LevelFilter::TRACE, None).is_empty());
        assert!(
            enabled
                .command
                .log_directives(
                    LevelFilter::INFO,
                    Some("info,base_proof_tee_nitro_enclave::transport=off")
                )
                .is_empty()
        );

        let server_cmd = Cli::command();
        let server_sub = server_cmd.find_subcommand("server").expect("server subcommand");
        let flag = server_sub
            .get_arguments()
            .find(|arg| arg.get_long() == Some("log-enclave-transport"))
            .expect("log-enclave-transport arg");
        assert_eq!(flag.get_env(), Some(std::ffi::OsStr::new("LOG_ENCLAVE_TRANSPORT")));
    }

    #[test]
    fn pending_hash_requires_registry() {
        let pending = B256::repeat_byte(1).to_string();
        let error = ProverRuntimeArgs::try_parse_from(runtime_args(&[
            "--tee-pending-image-hash",
            &pending,
        ]))
        .err()
        .expect("pending hash needs a registry");
        assert_eq!(error.kind(), clap::error::ErrorKind::MissingRequiredArgument);
    }

    #[test]
    fn pending_hash_rejects_zero() {
        let pending = B256::ZERO.to_string();
        let registry = Address::repeat_byte(1).to_string();
        let error = ProverRuntimeArgs::try_parse_from(runtime_args(&[
            "--tee-prover-registry-address",
            &registry,
            "--tee-pending-image-hash",
            &pending,
        ]))
        .err()
        .expect("zero pending hash must be rejected");
        assert_eq!(error.kind(), clap::error::ErrorKind::ValueValidation);
    }

    #[cfg(any(target_os = "linux", feature = "local"))]
    #[test]
    fn pending_hash_reaches_health_config() {
        let pending = B256::repeat_byte(1).to_string();
        let registry = Address::repeat_byte(1).to_string();
        let runtime = ProverRuntimeArgs::try_parse_from(runtime_args(&[
            "--tee-prover-registry-address",
            &registry,
            "--tee-pending-image-hash",
            &pending,
        ]))
        .unwrap();
        let config = runtime.registration_health_config().unwrap();
        assert_eq!(config.pending_image_hash, Some(B256::repeat_byte(1)));
    }
}
