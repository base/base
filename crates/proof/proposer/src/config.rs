//! Configuration types and validation for the proposer.

use std::{fmt, net::SocketAddr, num::NonZeroUsize, time::Duration};

use alloy_primitives::Address;
use base_cli_utils::{LogConfig, MetricsConfig};
use base_retry::RetryConfig;
use eyre::{Result, WrapErr};
use url::Url;

use crate::cli::Cli;

/// Validated proposer configuration.
pub struct ProposerConfig {
    /// Dry-run mode: source proofs but do not submit transactions onchain.
    pub dry_run: bool,
    /// URL of the prover RPC endpoint.
    pub prover_rpc: Url,
    /// URL of the L1 Ethereum RPC endpoint.
    pub l1_eth_rpc: Url,
    /// URL of the L2 Ethereum RPC endpoint.
    pub l2_eth_rpc: Url,
    /// Address of the `AnchorStateRegistry` contract on L1.
    pub anchor_state_registry_addr: Address,
    /// Address of the `DisputeGameFactory` contract on L1.
    pub dispute_game_factory_addr: Address,
    /// Game type ID for `AggregateVerifier` dispute games.
    pub game_type: u32,
    /// Polling interval for new blocks.
    pub poll_interval: Duration,
    /// RPC request timeout.
    pub rpc_timeout: Duration,
    /// URL of the rollup RPC endpoint.
    pub rollup_rpc: Url,
    /// Skip TLS certificate verification.
    pub skip_tls_verify: bool,
    /// Logging configuration.
    pub log: LogConfig,
    /// Metrics server configuration.
    pub metrics: MetricsConfig,
    /// Health server socket address.
    pub health_addr: SocketAddr,
    /// Admin RPC server socket address. `None` when admin is disabled.
    pub admin_addr: Option<SocketAddr>,
    /// RPC retry configuration.
    pub retry: RetryConfig,
    /// Signing configuration for L1 transaction submission.
    /// `None` when running in dry-run mode.
    pub signing: Option<base_tx_manager::SignerConfig>,
    /// Transaction manager configuration.
    /// `None` when running in dry-run mode.
    pub tx_manager: Option<base_tx_manager::TxManagerConfig>,
    /// Maximum number of concurrent RPC calls during the recovery scan.
    pub recovery_scan_concurrency: NonZeroUsize,
}

impl fmt::Debug for ProposerConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ProposerConfig")
            .field("dry_run", &self.dry_run)
            .field("prover_rpc", &Self::redacted_url(&self.prover_rpc))
            .field("l1_eth_rpc", &Self::redacted_url(&self.l1_eth_rpc))
            .field("l2_eth_rpc", &Self::redacted_url(&self.l2_eth_rpc))
            .field("anchor_state_registry_addr", &self.anchor_state_registry_addr)
            .field("dispute_game_factory_addr", &self.dispute_game_factory_addr)
            .field("game_type", &self.game_type)
            .field("poll_interval", &self.poll_interval)
            .field("rpc_timeout", &self.rpc_timeout)
            .field("rollup_rpc", &Self::redacted_url(&self.rollup_rpc))
            .field("skip_tls_verify", &self.skip_tls_verify)
            .field("log", &self.log)
            .field("metrics", &self.metrics)
            .field("health_addr", &self.health_addr)
            .field("admin_addr", &self.admin_addr)
            .field("retry", &self.retry)
            .field("signing", &self.signing)
            .field("tx_manager", &self.tx_manager)
            .field("recovery_scan_concurrency", &self.recovery_scan_concurrency)
            .finish()
    }
}

impl ProposerConfig {
    /// Returns an origin-only representation of `url` (`scheme://host[:port]`)
    /// so credentials, path API keys, and query parameters are never logged.
    pub fn redacted_url(url: &Url) -> String {
        url.origin().ascii_serialization()
    }

    /// Create a validated configuration from CLI arguments.
    pub fn from_cli(cli: Cli) -> Result<Self> {
        let Cli { proposer, logging, metrics, health, admin } = cli;

        for (url, flag) in [
            (&proposer.prover_rpc, "prover-rpc"),
            (&proposer.l1_eth_rpc, "l1-eth-rpc"),
            (&proposer.l2_eth_rpc, "l2-eth-rpc"),
            (&proposer.rollup_rpc, "rollup-rpc"),
        ] {
            if url.host().is_none() {
                eyre::bail!("invalid {flag} URL: missing host");
            }
            if !matches!(url.scheme(), "http" | "https") {
                eyre::bail!("invalid {flag} URL: scheme must be http or https");
            }
        }

        // `anchor_state_registry_addr` must point to the deployed `AnchorStateRegistry`
        // contract and is also passed as the parent-address sentinel for the first game
        // when no anchor game exists yet, so a zero address is invalid.
        if proposer.anchor_state_registry_addr == Address::ZERO {
            eyre::bail!("anchor-state-registry-addr must be non-zero address");
        }

        if proposer.dispute_game_factory_addr == Address::ZERO {
            eyre::bail!("dispute-game-factory-addr must be non-zero address");
        }

        if proposer.poll_interval.is_zero() {
            eyre::bail!("poll-interval must be greater than 0");
        }

        if proposer.rpc_timeout.is_zero() {
            eyre::bail!("rpc-timeout must be greater than 0");
        }

        if proposer.rpc_retry_initial_delay > proposer.rpc_retry_max_delay {
            eyre::bail!(
                "rpc-retry-initial-delay must be less than or equal to rpc-retry-max-delay"
            );
        }

        if metrics.enabled && metrics.port == 0 {
            eyre::bail!("metrics-port must be non-zero when metrics are enabled");
        }

        if health.port == 0 {
            eyre::bail!("health-port must be non-zero");
        }

        if admin.admin_enabled && admin.admin_port == 0 {
            eyre::bail!("admin-port must be non-zero when admin is enabled");
        }

        let (signing, tx_manager) = if proposer.dry_run {
            (None, None)
        } else {
            (
                Some(
                    base_tx_manager::SignerConfig::try_from(proposer.signer)
                        .wrap_err("invalid signing config")?,
                ),
                Some(
                    base_tx_manager::TxManagerConfig::try_from(proposer.tx_manager)
                        .wrap_err("invalid tx manager config")?,
                ),
            )
        };

        Ok(Self {
            dry_run: proposer.dry_run,
            prover_rpc: proposer.prover_rpc,
            l1_eth_rpc: proposer.l1_eth_rpc,
            l2_eth_rpc: proposer.l2_eth_rpc,
            anchor_state_registry_addr: proposer.anchor_state_registry_addr,
            dispute_game_factory_addr: proposer.dispute_game_factory_addr,
            game_type: proposer.game_type,
            poll_interval: proposer.poll_interval,
            rpc_timeout: proposer.rpc_timeout,
            rollup_rpc: proposer.rollup_rpc,
            skip_tls_verify: proposer.skip_tls_verify,
            log: LogConfig::from(logging),
            metrics: metrics.into(),
            health_addr: health.socket_addr(),
            admin_addr: admin
                .admin_enabled
                .then_some(SocketAddr::new(admin.admin_addr, admin.admin_port)),
            retry: RetryConfig::new(
                proposer.rpc_max_retries,
                proposer.rpc_retry_initial_delay,
                proposer.rpc_retry_max_delay,
            ),
            signing,
            tx_manager,
            recovery_scan_concurrency: proposer.recovery_scan_concurrency,
        })
    }
}

#[cfg(test)]
mod tests {
    use clap::Parser;

    use super::*;
    use crate::cli::{Cli, SignerCli};

    type InvalidCase = (fn(&mut Cli), &'static str);

    fn minimal_cli() -> Cli {
        Cli::try_parse_from([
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
            "--private-key",
            "0xac0974bec39a17e36ba4a6b4d238ff944bacb478cbed5efcae784d7bf4f2ff80",
        ])
        .unwrap()
    }

    fn assert_invalid_after(mutate: impl FnOnce(&mut Cli), expected: &'static str) {
        let mut cli = minimal_cli();
        mutate(&mut cli);
        assert_eq!(ProposerConfig::from_cli(cli).unwrap_err().to_string(), expected);
    }

    #[test]
    fn test_valid_config_maps_cli_fields() {
        let mut cli = minimal_cli();
        cli.proposer.rpc_max_retries = 7;
        cli.proposer.recovery_scan_concurrency = 4.try_into().unwrap();
        cli.admin.admin_enabled = true;

        let config = ProposerConfig::from_cli(cli).unwrap();

        assert!(!config.dry_run);
        assert_eq!(config.game_type, 1);
        assert_eq!(config.retry.max_attempts, Some(7));
        assert_eq!(config.recovery_scan_concurrency, NonZeroUsize::new(4).unwrap());
        assert_eq!(config.admin_addr.unwrap().port(), 8545);
        assert!(matches!(config.signing, Some(base_tx_manager::SignerConfig::Local { .. })));
        assert!(config.tx_manager.is_some());
    }

    #[test]
    fn test_invalid_values() {
        let cases: [InvalidCase; 12] = [
            (
                |cli| cli.proposer.poll_interval = Duration::ZERO,
                "poll-interval must be greater than 0",
            ),
            (|cli| cli.proposer.rpc_timeout = Duration::ZERO, "rpc-timeout must be greater than 0"),
            (
                |cli| {
                    cli.proposer.rpc_retry_initial_delay = Duration::from_secs(5);
                    cli.proposer.rpc_retry_max_delay = Duration::from_secs(1);
                },
                "rpc-retry-initial-delay must be less than or equal to rpc-retry-max-delay",
            ),
            (
                |cli| {
                    cli.metrics.enabled = true;
                    cli.metrics.port = 0;
                },
                "metrics-port must be non-zero when metrics are enabled",
            ),
            (|cli| cli.health.port = 0, "health-port must be non-zero"),
            (
                |cli| {
                    cli.admin.admin_enabled = true;
                    cli.admin.admin_port = 0;
                },
                "admin-port must be non-zero when admin is enabled",
            ),
            (
                |cli| cli.proposer.anchor_state_registry_addr = Address::ZERO,
                "anchor-state-registry-addr must be non-zero address",
            ),
            (
                |cli| cli.proposer.dispute_game_factory_addr = Address::ZERO,
                "dispute-game-factory-addr must be non-zero address",
            ),
            (
                |cli| cli.proposer.prover_rpc = Url::parse("ws://localhost:8080").unwrap(),
                "invalid prover-rpc URL: scheme must be http or https",
            ),
            (
                |cli| cli.proposer.l1_eth_rpc = Url::parse("wss://localhost:8545").unwrap(),
                "invalid l1-eth-rpc URL: scheme must be http or https",
            ),
            (
                |cli| cli.proposer.l2_eth_rpc = Url::parse("ftp://localhost:9545").unwrap(),
                "invalid l2-eth-rpc URL: scheme must be http or https",
            ),
            (
                |cli| cli.proposer.rollup_rpc = Url::parse("tcp://localhost:7545").unwrap(),
                "invalid rollup-rpc URL: scheme must be http or https",
            ),
        ];

        for (mutate, expected) in cases {
            assert_invalid_after(mutate, expected);
        }
    }

    #[test]
    fn test_disabled_servers_allow_zero_ports() {
        let mut cli = minimal_cli();
        cli.metrics.enabled = false;
        cli.metrics.port = 0;
        cli.admin.admin_enabled = false;
        cli.admin.admin_port = 0;
        assert!(ProposerConfig::from_cli(cli).is_ok());
    }

    #[test]
    fn test_url_without_host() {
        assert_invalid_after(
            |cli| cli.proposer.prover_rpc = Url::parse("file:///some/path").unwrap(),
            "invalid prover-rpc URL: missing host",
        );
    }

    #[test]
    fn test_https_urls_and_equal_retry_delays_are_allowed() {
        let mut cli = minimal_cli();
        cli.proposer.prover_rpc = Url::parse("https://prover.example.com").unwrap();
        cli.proposer.l1_eth_rpc = Url::parse("https://l1.example.com").unwrap();
        cli.proposer.l2_eth_rpc = Url::parse("https://l2.example.com").unwrap();
        cli.proposer.rollup_rpc = Url::parse("https://rollup.example.com").unwrap();
        cli.proposer.rpc_retry_initial_delay = Duration::from_secs(2);
        cli.proposer.rpc_retry_max_delay = Duration::from_secs(2);
        assert!(ProposerConfig::from_cli(cli).is_ok());
    }

    #[test]
    fn test_signing_config_none_provided() {
        let mut cli = minimal_cli();
        cli.proposer.signer =
            SignerCli { private_key: None, signer_endpoint: None, signer_address: None };
        let result = ProposerConfig::from_cli(cli);
        assert_eq!(result.unwrap_err().to_string(), "invalid signing config");
    }

    #[test]
    fn test_dry_run_skips_signer_validation() {
        let mut cli = minimal_cli();
        cli.proposer.dry_run = true;
        cli.proposer.signer =
            SignerCli { private_key: None, signer_endpoint: None, signer_address: None };
        let config = ProposerConfig::from_cli(cli).unwrap();
        assert!(config.dry_run);
        assert!(config.signing.is_none());
        assert!(config.tx_manager.is_none());
    }

    #[test]
    fn test_redacted_url_strips_userinfo_path_and_query() {
        for (raw, expected) in [
            (
                "https://user:secret@rpc.example.com:8545/v2/api-key?token=xyz#frag",
                "https://rpc.example.com:8545",
            ),
            ("https://rpc.example.com/v2/api-key?api_key=123", "https://rpc.example.com"),
            ("http://127.0.0.1:8545/secret?key=val", "http://127.0.0.1:8545"),
            ("http://[::1]:8545/secret", "http://[::1]:8545"),
        ] {
            let url = Url::parse(raw).unwrap();
            assert_eq!(ProposerConfig::redacted_url(&url), expected);
        }
    }

    #[test]
    fn test_config_debug_redacts_rpc_urls() {
        let mut cli = minimal_cli();
        cli.proposer.prover_rpc =
            Url::parse("https://u1:p1@prover.example.com:8080/prover-key?k=v1").unwrap();
        cli.proposer.l1_eth_rpc =
            Url::parse("https://u2:p2@l1.example.com:8545/l1-key?k=v2").unwrap();
        cli.proposer.l2_eth_rpc =
            Url::parse("https://u3:p3@l2.example.com:9545/l2-key?k=v3").unwrap();
        cli.proposer.rollup_rpc =
            Url::parse("https://u4:p4@rollup.example.com:7545/rollup-key?k=v4").unwrap();
        let config = ProposerConfig::from_cli(cli).unwrap();
        let debug = format!("{config:?}");

        for origin in [
            "https://prover.example.com:8080",
            "https://l1.example.com:8545",
            "https://l2.example.com:9545",
            "https://rollup.example.com:7545",
        ] {
            assert!(debug.contains(origin), "missing origin {origin} in {debug}");
        }
        for secret in [
            "u1",
            "p1",
            "prover-key",
            "v1",
            "u2",
            "p2",
            "l1-key",
            "v2",
            "u3",
            "p3",
            "l2-key",
            "v3",
            "u4",
            "p4",
            "rollup-key",
            "v4",
        ] {
            assert!(!debug.contains(secret), "leaked {secret} in {debug}");
        }
    }
}
