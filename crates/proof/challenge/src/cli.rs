//! CLI argument definitions for the challenger.
//!
//! All flags use the `BASE_CHALLENGER_` environment-variable prefix
//! (e.g. `BASE_CHALLENGER_L1_ETH_RPC`). The default metrics port is **7300**.

use std::time::Duration;

use alloy_primitives::Address;
use base_cli_utils::CliStyles;
use clap::Parser;
use url::Url;

base_cli_utils::define_cli_env!("BASE_CHALLENGER");
base_cli_utils::define_log_args!("BASE_CHALLENGER");
base_cli_utils::define_metrics_args!("BASE_CHALLENGER", 7300);
base_cli_utils::define_health_args!("BASE_CHALLENGER", 8080);
base_tx_manager::define_signer_cli!("BASE_CHALLENGER");
base_tx_manager::define_tx_manager_cli!("BASE_CHALLENGER", tx_send_timeout_default = "10m");

/// Challenger - ZK-proof dispute game challenger for Base.
#[derive(Debug, Parser)]
#[command(name = "challenger")]
#[command(version, about, long_about = None)]
#[command(styles = CliStyles::init())]
pub struct Cli {
    /// Challenger configuration arguments.
    #[command(flatten)]
    pub challenger: ChallengerArgs,

    /// Logging configuration arguments.
    #[command(flatten)]
    pub logging: LogArgs,

    /// Metrics configuration arguments.
    #[command(flatten)]
    pub metrics: MetricsArgs,

    /// Health server configuration arguments.
    #[command(flatten)]
    pub health: HealthArgs,
}

/// Core challenger configuration arguments.
#[derive(Debug, Parser)]
#[command(next_help_heading = "Challenger")]
pub struct ChallengerArgs {
    /// URL of the L1 Ethereum RPC endpoint.
    #[arg(long = "l1-eth-rpc", env = cli_env!("L1_ETH_RPC"))]
    pub l1_eth_rpc: Url,

    /// URL of the L2 Ethereum RPC endpoint.
    #[arg(long = "l2-eth-rpc", env = cli_env!("L2_ETH_RPC"))]
    pub l2_eth_rpc: Url,

    /// Address of the `DisputeGameFactory` contract on L1.
    #[arg(long = "dispute-game-factory-addr", env = cli_env!("DISPUTE_GAME_FACTORY_ADDR"))]
    pub dispute_game_factory_addr: Address,

    /// Address of the `AnchorStateRegistry` contract on L1.
    #[arg(long = "anchor-state-registry-addr", env = cli_env!("ANCHOR_STATE_REGISTRY_ADDR"))]
    pub anchor_state_registry_addr: Address,

    /// Game type IDs for `AggregateVerifier` dispute games.
    ///
    /// Accepts comma-separated values (`--game-type 621,622` or `BASE_CHALLENGER_GAME_TYPE=621,622`)
    /// or repeated flags (`--game-type 621 --game-type 622`).
    #[arg(
        long = "game-type",
        alias = "game-types",
        env = cli_env!("GAME_TYPE"),
        value_delimiter = ',',
        required = true,
    )]
    pub game_types: Vec<u32>,

    /// Polling interval for new dispute games (e.g., "12s", "1m").
    #[arg(
        long = "poll-interval",
        env = cli_env!("POLL_INTERVAL"),
        default_value = "12s",
        value_parser = humantime::parse_duration
    )]
    pub poll_interval: Duration,

    /// URL of the ZK RPC endpoint.
    #[arg(long = "zk-rpc-url", env = cli_env!("ZK_RPC_URL"))]
    pub zk_rpc_url: Url,

    /// Timeout for individual gRPC requests to the ZK proof service
    /// (e.g., "30s", "1m").
    #[arg(
        long = "zk-request-timeout",
        env = cli_env!("ZK_REQUEST_TIMEOUT"),
        default_value = "30s",
        value_parser = humantime::parse_duration
    )]
    pub zk_request_timeout: Duration,

    /// Maximum wall-clock time to wait for a ZK proof session before treating it as failed and
    /// retrying (e.g., "30m", "2h"). Should be set above the typical proof generation time.
    #[arg(
        long = "max-proof-duration",
        env = cli_env!("MAX_PROOF_DURATION"),
        default_value = "4h",
        value_parser = humantime::parse_duration
    )]
    pub max_proof_duration: Duration,

    /// Retryable TEE submission failures to tolerate before falling back to ZK.
    /// Set to 0 to fall back immediately on the first retryable TEE tx error.
    #[arg(
        long = "tee-submit-retry-limit",
        env = cli_env!("TEE_SUBMIT_RETRY_LIMIT"),
        default_value = "3"
    )]
    pub tee_submit_retry_limit: u32,

    /// Signer configuration (local private key or remote sidecar).
    #[command(flatten)]
    pub signer: SignerCli,

    /// Transaction manager configuration (fee limits, confirmations, timeouts).
    #[command(flatten)]
    pub tx_manager: TxManagerCli,

    /// Deprecated and ignored; use `--bond-discovery-lookback-duration`.
    ///
    /// Still accepted so existing deployments keep starting.
    #[arg(
        long = "bond-discovery-lookback-games",
        env = cli_env!("BOND_DISCOVERY_LOOKBACK_GAMES")
    )]
    pub bond_discovery_lookback_games: Option<u64>,

    /// How far back, by game creation time, bond discovery scans the factory
    /// (e.g., "30days", "720h").
    ///
    /// Must exceed the longest time a game can still need a bond action after
    /// it is created: its resolution delay, including any extensions from
    /// challenges or nullifications, plus the `DelayedWETH` withdrawal delay.
    /// Games created earlier are not discovered, so their bonds are never
    /// claimed; one is resolved only as the ancestor of a discovered game. The
    /// default leaves a wide margin over both delays and over challenger
    /// downtime.
    #[arg(
        long = "bond-discovery-lookback-duration",
        env = cli_env!("BOND_DISCOVERY_LOOKBACK_DURATION"),
        default_value = "30days",
        value_parser = humantime::parse_duration
    )]
    pub bond_discovery_lookback_duration: Duration,

    /// How often the bond lookback window is scanned from scratch.
    #[arg(
        long = "bond-discovery-interval",
        env = cli_env!("BOND_DISCOVERY_INTERVAL"),
        default_value = "300s",
        value_parser = humantime::parse_duration
    )]
    pub bond_discovery_interval: Duration,

    /// Comma-separated list of addresses to claim bonds on behalf of.
    ///
    /// When set, the challenger will automatically resolve games and claim
    /// bond credits for games where the `bondRecipient` matches any of
    /// these addresses. Requires two `claimCredit()` calls per game with
    /// a `DelayedWETH` delay in between.
    #[arg(
        long = "bond-claim-addresses",
        env = cli_env!("BOND_CLAIM_ADDRESSES"),
        value_delimiter = ','
    )]
    pub bond_claim_addresses: Vec<Address>,
}
