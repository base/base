//! CLI argument definitions for proposer.

use std::{num::NonZeroUsize, time::Duration};

use alloy_primitives::Address;
use base_cli_utils::CliStyles;
use clap::{Args, Parser};
use url::Url;

use crate::DriverConfig;

base_cli_utils::define_cli_env!("BASE_PROPOSER");
base_cli_utils::define_log_args!("BASE_PROPOSER");
base_cli_utils::define_metrics_args!("BASE_PROPOSER", 7300);
base_cli_utils::define_health_args!("BASE_PROPOSER", 8080);
base_tx_manager::define_signer_cli!("BASE_PROPOSER");
base_tx_manager::define_tx_manager_cli!("BASE_PROPOSER", tx_send_timeout_default = "10m");

/// Proposer - TEE-based output proposal generation for Base.
#[derive(Debug, Parser)]
#[command(name = "proposer")]
#[command(version, about, long_about = None)]
#[command(styles = CliStyles::init())]
pub struct Cli {
    /// Proposer configuration arguments.
    #[command(flatten)]
    pub proposer: ProposerArgs,

    /// Logging configuration arguments.
    #[command(flatten)]
    pub logging: LogArgs,

    /// Metrics configuration arguments.
    #[command(flatten)]
    pub metrics: MetricsArgs,

    /// Health server configuration arguments.
    #[command(flatten)]
    pub health: HealthArgs,

    /// Admin RPC configuration arguments.
    #[command(flatten)]
    pub admin: AdminArgs,
}

/// Core proposer configuration arguments.
#[derive(Args, derive_more::Debug)]
#[command(next_help_heading = "Proposer")]
pub struct ProposerArgs {
    /// Dry-run mode: source proofs but do not submit transactions onchain.
    #[arg(long = "dry-run", env = cli_env!("DRY_RUN"))]
    pub dry_run: bool,

    /// URL of the prover RPC endpoint.
    #[arg(long = "prover-rpc", env = cli_env!("PROVER_RPC"), hide_env_values = true)]
    #[debug("{:?}", prover_rpc.origin().ascii_serialization())]
    pub prover_rpc: Url,

    /// URL of the L1 Ethereum RPC endpoint.
    #[arg(long = "l1-eth-rpc", env = cli_env!("L1_ETH_RPC"), hide_env_values = true)]
    #[debug("{:?}", l1_eth_rpc.origin().ascii_serialization())]
    pub l1_eth_rpc: Url,

    /// URL of the L2 Ethereum RPC endpoint.
    #[arg(long = "l2-eth-rpc", env = cli_env!("L2_ETH_RPC"), hide_env_values = true)]
    #[debug("{:?}", l2_eth_rpc.origin().ascii_serialization())]
    pub l2_eth_rpc: Url,

    /// Address of the `AnchorStateRegistry` contract on L1.
    #[arg(long = "anchor-state-registry-addr", env = cli_env!("ANCHOR_STATE_REGISTRY_ADDR"))]
    pub anchor_state_registry_addr: Address,

    /// Address of the `DisputeGameFactory` contract on L1.
    #[arg(long = "dispute-game-factory-addr", env = cli_env!("DISPUTE_GAME_FACTORY_ADDR"))]
    pub dispute_game_factory_addr: Address,

    /// Game type ID for `AggregateVerifier` dispute games.
    #[arg(long = "game-type", env = cli_env!("GAME_TYPE"))]
    pub game_type: u32,

    /// Polling interval for new blocks (e.g., "12s", "1m").
    #[arg(
        long = "poll-interval",
        env = cli_env!("POLL_INTERVAL"),
        default_value = "12s",
        value_parser = humantime::parse_duration
    )]
    pub poll_interval: Duration,

    /// RPC request timeout (e.g., "30s", "1m").
    #[arg(
        long = "rpc-timeout",
        env = cli_env!("RPC_TIMEOUT"),
        default_value = "30s",
        value_parser = humantime::parse_duration
    )]
    pub rpc_timeout: Duration,

    /// URL of the rollup RPC endpoint.
    #[arg(long = "rollup-rpc", env = cli_env!("ROLLUP_RPC"), hide_env_values = true)]
    #[debug("{:?}", rollup_rpc.origin().ascii_serialization())]
    pub rollup_rpc: Url,

    /// Skip TLS certificate verification for L1, L2, and rollup RPC connections.
    #[arg(long = "skip-tls-verify", env = cli_env!("SKIP_TLS_VERIFY"))]
    pub skip_tls_verify: bool,

    /// Maximum number of retry attempts for RPC operations.
    #[arg(long = "rpc-max-retries", env = cli_env!("RPC_MAX_RETRIES"), default_value_t = 5)]
    pub rpc_max_retries: u32,

    /// Initial delay for exponential backoff (e.g., "100ms", "1s").
    #[arg(
        long = "rpc-retry-initial-delay",
        env = cli_env!("RPC_RETRY_INITIAL_DELAY"),
        default_value = "100ms",
        value_parser = humantime::parse_duration
    )]
    pub rpc_retry_initial_delay: Duration,

    /// Maximum delay between retry attempts (e.g., "10s", "1m").
    #[arg(
        long = "rpc-retry-max-delay",
        env = cli_env!("RPC_RETRY_MAX_DELAY"),
        default_value = "10s",
        value_parser = humantime::parse_duration
    )]
    pub rpc_retry_max_delay: Duration,

    /// Signer configuration (local key or remote sidecar).
    #[command(flatten)]
    pub signer: SignerCli,

    /// Maximum number of concurrent RPC calls during the recovery scan.
    #[arg(
        long = "recovery-scan-concurrency",
        env = cli_env!("RECOVERY_SCAN_CONCURRENCY"),
        default_value_t = DriverConfig::DEFAULT_RECOVERY_SCAN_CONCURRENCY,
        value_parser = clap::value_parser!(NonZeroUsize)
    )]
    pub recovery_scan_concurrency: NonZeroUsize,

    /// Maximum number of proof ranges dispatched ahead of the confirmed tip.
    #[arg(
        long = "max-in-flight-proofs",
        env = cli_env!("MAX_IN_FLIGHT_PROOFS"),
        default_value_t = DriverConfig::DEFAULT_MAX_IN_FLIGHT_PROOFS,
        value_parser = clap::value_parser!(NonZeroUsize)
    )]
    pub max_in_flight_proofs: NonZeroUsize,

    /// Transaction manager configuration.
    #[command(flatten)]
    pub tx_manager: TxManagerCli,
}

/// Admin RPC server configuration arguments.
#[derive(Debug, Args)]
#[command(next_help_heading = "Admin RPC")]
pub struct AdminArgs {
    /// Enable the admin RPC server.
    #[arg(long = "rpc.enable-admin", env = cli_env!("RPC_ENABLE_ADMIN"))]
    pub admin_enabled: bool,

    /// Admin RPC server bind address.
    #[arg(
        long = "rpc.addr",
        default_value = "127.0.0.1",
        env = cli_env!("RPC_ADDR")
    )]
    pub admin_addr: std::net::IpAddr,

    /// Admin RPC server port.
    #[arg(
        long = "rpc.port",
        default_value_t = 8545,
        env = cli_env!("RPC_PORT")
    )]
    pub admin_port: u16,
}

#[cfg(test)]
mod tests {
    use clap::CommandFactory;

    use super::*;

    #[test]
    fn test_cli_defaults() {
        let cli = Cli::try_parse_from([
            "proposer",
            "--prover-rpc",
            "http://localhost:8080",
            "--l1-eth-rpc",
            "http://localhost:8545",
            "--l2-eth-rpc",
            "http://localhost:9545",
            "--anchor-state-registry-addr",
            "0x1234567890123456789012345678901234567890",
            "--dispute-game-factory-addr",
            "0x2234567890123456789012345678901234567890",
            "--game-type",
            "1",
            "--rollup-rpc",
            "http://localhost:7545",
        ])
        .unwrap();

        assert_eq!(cli.proposer.poll_interval, Duration::from_secs(12));
        assert_eq!(cli.proposer.rpc_timeout, Duration::from_secs(30));

        assert!(!cli.admin.admin_enabled);
        assert_eq!(cli.admin.admin_addr, std::net::Ipv4Addr::LOCALHOST);
        assert_eq!(cli.admin.admin_port, 8545);

        assert_eq!(cli.proposer.rpc_max_retries, 5);
        assert_eq!(cli.proposer.rpc_retry_initial_delay, Duration::from_millis(100));
        assert_eq!(cli.proposer.rpc_retry_max_delay, Duration::from_secs(10));
        assert_eq!(cli.proposer.max_in_flight_proofs.get(), 8);
    }

    #[test]
    fn test_recovery_scan_concurrency_zero_rejected() {
        let result = Cli::try_parse_from([
            "proposer",
            "--prover-rpc",
            "http://localhost:8080",
            "--l1-eth-rpc",
            "http://localhost:8545",
            "--l2-eth-rpc",
            "http://localhost:9545",
            "--anchor-state-registry-addr",
            "0x1234567890123456789012345678901234567890",
            "--dispute-game-factory-addr",
            "0x2234567890123456789012345678901234567890",
            "--game-type",
            "1",
            "--rollup-rpc",
            "http://localhost:7545",
            "--recovery-scan-concurrency",
            "0",
        ]);

        assert!(result.is_err());
    }

    #[test]
    fn test_max_in_flight_proofs_zero_rejected() {
        let result = Cli::try_parse_from([
            "proposer",
            "--prover-rpc",
            "http://localhost:8080",
            "--l1-eth-rpc",
            "http://localhost:8545",
            "--l2-eth-rpc",
            "http://localhost:9545",
            "--anchor-state-registry-addr",
            "0x1234567890123456789012345678901234567890",
            "--dispute-game-factory-addr",
            "0x2234567890123456789012345678901234567890",
            "--game-type",
            "1",
            "--rollup-rpc",
            "http://localhost:7545",
            "--max-in-flight-proofs",
            "0",
        ]);

        assert!(result.is_err());
    }

    #[test]
    fn test_proposer_args_debug_redacts_rpc_and_signer_urls() {
        let cli = Cli::try_parse_from([
            "proposer",
            "--prover-rpc",
            "https://u1:p1@prover.example.com/v2/secret-prover?key=pv",
            "--l1-eth-rpc",
            "https://u2:p2@l1.example.com:8545/v2/secret-l1?key=l1",
            "--l2-eth-rpc",
            "https://u3:p3@l2.example.com/v2/secret-l2?key=l2",
            "--anchor-state-registry-addr",
            "0x1234567890123456789012345678901234567890",
            "--dispute-game-factory-addr",
            "0x2234567890123456789012345678901234567890",
            "--game-type",
            "1",
            "--rollup-rpc",
            "https://u4:p4@rollup.example.com/v2/secret-rollup?key=ro",
            "--signer-endpoint",
            "https://u5:p5@signer.example.com:8546/v2/secret-signer?key=sg",
            "--signer-address",
            "0x3234567890123456789012345678901234567890",
        ])
        .unwrap();

        let debug = format!("{cli:?}");

        for (origin, secrets) in [
            ("https://prover.example.com", ["u1", "p1", "secret-prover", "key=pv"]),
            ("https://l1.example.com:8545", ["u2", "p2", "secret-l1", "key=l1"]),
            ("https://l2.example.com", ["u3", "p3", "secret-l2", "key=l2"]),
            ("https://rollup.example.com", ["u4", "p4", "secret-rollup", "key=ro"]),
            ("https://signer.example.com:8546", ["u5", "p5", "secret-signer", "key=sg"]),
        ] {
            assert!(debug.contains(origin), "missing origin {origin} in {debug}");
            for secret in secrets {
                assert!(!debug.contains(secret), "leaked secret {secret} in {debug}");
            }
        }
    }

    #[test]
    fn test_rpc_and_signer_url_env_values_hidden_in_help() {
        let cmd = Cli::command();
        for long_name in [
            "prover-rpc",
            "l1-eth-rpc",
            "l2-eth-rpc",
            "rollup-rpc",
            "private-key",
            "signer-endpoint",
        ] {
            let arg = cmd
                .get_arguments()
                .find(|a| a.get_long() == Some(long_name))
                .unwrap_or_else(|| panic!("{long_name} arg should exist"));
            assert!(
                arg.is_hide_env_values_set(),
                "{long_name} should hide its env value from --help"
            );
        }
    }
}
