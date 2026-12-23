use std::{collections::HashSet, ffi::OsString, fmt::Display, str::FromStr, time::Duration};

use alloy_primitives::{Address, Bytes};
use anyhow::{Context, ensure};
use clap::{
    Parser,
    error::{ContextKind, ContextValue},
};

use crate::{RpcUrl, StatsdArgs};

/// Comma-separated values. Whitespace and double quotes around each entry are trimmed and
/// empty entries are dropped, so quoted multi-line blocks and trailing commas are accepted.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct List<T>(pub Vec<T>);

impl<T> FromStr for List<T>
where
    T: FromStr,
    T::Err: Display,
{
    type Err = anyhow::Error;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        value
            .split(',')
            .map(|entry| entry.trim_matches(|c: char| c.is_whitespace() || c == '"'))
            .filter(|entry| !entry.is_empty())
            .enumerate()
            .map(|(index, entry)| {
                // Entries can hold credentials, so errors name the position only.
                entry.parse().map_err(|error| anyhow::anyhow!("entry {}: {error}", index + 1))
            })
            .collect::<Result<_, _>>()
            .map(Self)
    }
}

/// A value for which an empty string means unset.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Optional<T>(pub Option<T>);

impl<T: FromStr> FromStr for Optional<T> {
    type Err = T::Err;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        let value = value.trim();
        if value.is_empty() { Ok(Self(None)) } else { value.parse().map(|value| Self(Some(value))) }
    }
}

/// A balance to report, written `metric|address|calldata`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ContractBalanceCall {
    /// Metric the balance is reported as.
    pub metric: String,
    /// Contract to call, or the account to read when `calldata` is empty.
    pub address: Address,
    /// Call returning a `uint256`. Empty reads the native balance instead.
    pub calldata: Bytes,
}

impl FromStr for ContractBalanceCall {
    type Err = anyhow::Error;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        let fields: Vec<_> = value.split('|').map(str::trim).collect();
        let [metric, address, calldata] = fields[..] else {
            anyhow::bail!("expected metric|address|calldata, got {value}");
        };
        ensure!(!metric.is_empty(), "missing metric name in {value}");
        Ok(Self {
            metric: metric.to_string(),
            address: address.parse().with_context(|| format!("invalid address {address}"))?,
            calldata: calldata.parse().with_context(|| format!("invalid calldata {calldata}"))?,
        })
    }
}

/// A canary builder to monitor, written `name|rpcURL`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CanaryBuilder {
    /// Value of the `canary` tag.
    pub name: String,
    /// RPC endpoint of the builder.
    pub rpc_url: RpcUrl,
    /// Whether the entry has the deprecated third field, which is ignored.
    pub has_ignored_field: bool,
}

impl FromStr for CanaryBuilder {
    type Err = anyhow::Error;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        let fields: Vec<_> = value.split('|').map(str::trim).collect();
        let (&[name, rpc_url] | &[name, rpc_url, _]) = &fields[..] else {
            anyhow::bail!("expected name|rpcURL");
        };
        ensure!(!name.is_empty(), "missing canary builder name");
        Ok(Self {
            name: name.to_string(),
            rpc_url: rpc_url.parse()?,
            has_ignored_field: fields.len() == 3,
        })
    }
}

/// Canary builders with unique names.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CanaryBuilders(pub Vec<CanaryBuilder>);

impl FromStr for CanaryBuilders {
    type Err = anyhow::Error;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        let List(builders) = value.parse::<List<CanaryBuilder>>()?;
        let mut names = HashSet::new();
        for builder in &builders {
            ensure!(names.insert(&builder.name), "duplicate canary builder name {}", builder.name);
        }
        Ok(Self(builders))
    }
}

/// Contract that output proposals are read from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OutputSource {
    /// Dispute games of one type.
    DisputeGameFactory {
        /// Factory that the games are registered in.
        factory: Address,
        /// Type of the games that carry output proposals.
        game_type: u32,
    },
    /// Legacy output oracle.
    OutputOracle(Address),
}

/// Command-line and environment configuration of the collector.
#[derive(Debug, Clone, Parser)]
#[command(name = "rpc-collector", about = "Collects chain and node metrics from L1 and L2 RPCs")]
pub struct RpcCollectorArgs {
    /// L1 RPC URL.
    #[arg(long, env = "RPC_COLLECTOR_RPC_L1_URL", hide_env_values = true)]
    pub l1_rpc_url: RpcUrl,

    /// L2 RPC URL.
    #[arg(long, env = "RPC_COLLECTOR_RPC_L2_URL", hide_env_values = true)]
    pub l2_rpc_url: RpcUrl,

    /// Interval between polls for new L1 blocks, in milliseconds.
    #[arg(
        long = "poll-l1-ms",
        env = "RPC_COLLECTOR_POLL_L1_INTERVAL_MS",
        value_parser = RpcCollectorArgs::parse_poll_interval
    )]
    pub poll_l1_interval: Duration,

    /// Interval between polls for new L2 blocks, in milliseconds.
    #[arg(
        long = "poll-l2-ms",
        env = "RPC_COLLECTOR_POLL_L2_INTERVAL_MS",
        value_parser = RpcCollectorArgs::parse_poll_interval
    )]
    pub poll_l2_interval: Duration,

    /// Interval between node health checks, in milliseconds.
    #[arg(
        long = "poll-health-check-ms",
        env = "RPC_COLLECTOR_POLL_HEALTH_CHECK_INTERVAL_MS",
        value_parser = RpcCollectorArgs::parse_poll_interval
    )]
    pub poll_health_check_interval: Duration,

    /// Optimism portal contract on L1.
    #[arg(long, env = "RPC_COLLECTOR_OPTIMISM_PORTAL_ADDRESS")]
    pub optimism_portal_address: Address,

    /// Output oracle contract on L1. Ignored when a dispute game factory is set.
    #[arg(
        long,
        env = "RPC_COLLECTOR_OUTPUT_ORACLE_ADDRESS",
        default_value = "",
        hide_default_value = true
    )]
    pub output_oracle_address: Optional<Address>,

    /// Dispute game factory contract on L1.
    #[arg(
        long,
        env = "RPC_COLLECTOR_DISPUTE_GAME_FACTORY_ADDRESS",
        default_value = "",
        hide_default_value = true
    )]
    pub dispute_game_factory_address: Optional<Address>,

    /// Type of the dispute games that output proposals are read from. Required with a dispute game
    /// factory.
    #[arg(
        long,
        env = "RPC_COLLECTOR_DISPUTE_GAME_TYPE",
        default_value = "",
        hide_default_value = true
    )]
    pub dispute_game_type: Optional<u32>,

    /// Standard bridge contract on L1.
    #[arg(long, env = "RPC_COLLECTOR_L1_STANDARD_BRIDGE_ADDRESS")]
    pub l1_standard_bridge_address: Address,

    /// Output proposer account on L1.
    #[arg(long, env = "RPC_COLLECTOR_ETHEREUM_PROPOSER_ADDRESS")]
    pub ethereum_proposer_address: Address,

    /// Batcher account on L1.
    #[arg(long, env = "RPC_COLLECTOR_ETHEREUM_BATCHER_ADDRESS")]
    pub ethereum_batcher_address: Address,

    /// Batch inbox account on L1.
    #[arg(long, env = "RPC_COLLECTOR_ETHEREUM_BATCH_INBOX_ADDRESS")]
    pub ethereum_batch_inbox_address: Address,

    /// Fee disburser contract on L2. Unset disables its event counter.
    #[arg(
        long,
        env = "RPC_COLLECTOR_FEE_DISBURSER_ADDRESS",
        default_value = "",
        hide_default_value = true
    )]
    pub fee_disburser_address: Optional<Address>,

    /// Balance tracker contract on L1. Unset disables its event counters.
    #[arg(
        long,
        env = "RPC_COLLECTOR_BALANCE_TRACKER_ADDRESS",
        default_value = "",
        hide_default_value = true
    )]
    pub balance_tracker_address: Optional<Address>,

    /// Comma-separated RPC URLs of L2 nodes to health check.
    #[arg(long, env = "RPC_COLLECTOR_L2_NODES", hide_env_values = true)]
    pub l2_nodes: List<RpcUrl>,

    /// Sequencer RPC URL.
    #[arg(long, env = "RPC_COLLECTOR_L2_SEQUENCER", hide_env_values = true)]
    pub l2_sequencer: RpcUrl,

    /// Comma-separated RPC URLs of L1 nodes to health check.
    #[arg(long, env = "RPC_COLLECTOR_L1_NODES", hide_env_values = true)]
    pub l1_nodes: List<RpcUrl>,

    /// Age past which an L1 node's latest block counts as stalled, in milliseconds.
    #[arg(
        long = "l1-nodes-grace-period-ms",
        env = "RPC_COLLECTOR_L1_NODES_GRACE_PERIOD_MS",
        value_parser = RpcCollectorArgs::parse_millis
    )]
    pub l1_nodes_grace_period: Duration,

    /// Age past which an L2 node's latest block counts as stalled, in milliseconds.
    #[arg(
        long = "l2-nodes-grace-period-ms",
        env = "RPC_COLLECTOR_L2_NODES_GRACE_PERIOD_MS",
        value_parser = RpcCollectorArgs::parse_millis
    )]
    pub l2_nodes_grace_period: Duration,

    /// Comma-separated `metric|address|calldata` balances to report from L1.
    #[arg(
        long,
        env = "RPC_COLLECTOR_L1_CONTRACT_BALANCE_CALLS",
        default_value = "",
        hide_default_value = true
    )]
    pub l1_contract_balance_calls: List<ContractBalanceCall>,

    /// Comma-separated `metric|address|calldata` balances to report from L2.
    #[arg(
        long,
        env = "RPC_COLLECTOR_L2_CONTRACT_BALANCE_CALLS",
        default_value = "",
        hide_default_value = true
    )]
    pub l2_contract_balance_calls: List<ContractBalanceCall>,

    /// Comma-separated base URLs of snapshot buckets.
    #[arg(
        long = "snapshots-s3-bucket",
        env = "RPC_COLLECTOR_SNAPSHOT_BUCKETS",
        default_value = "",
        hide_default_value = true
    )]
    pub snapshots_s3_buckets: List<String>,

    /// URL of the v2 snapshots API. Used only together with the network.
    #[arg(
        long,
        env = "RPC_COLLECTOR_SNAPSHOT_V2_API_URL",
        default_value = "",
        hide_default_value = true,
        hide_env_values = true
    )]
    pub snapshots_v2_api_url: Optional<RpcUrl>,

    /// Network to select from the v2 snapshots API.
    #[arg(
        long,
        env = "RPC_COLLECTOR_SNAPSHOT_V2_NETWORK",
        default_value = "",
        hide_default_value = true
    )]
    pub snapshots_v2_network: Optional<String>,

    /// Comma-separated RPC URLs of third-party L2 nodes to health check.
    #[arg(
        long,
        env = "RPC_COLLECTOR_EXTERNAL_NODES_URL",
        default_value = "",
        hide_default_value = true,
        hide_env_values = true
    )]
    pub external_nodes_url: List<RpcUrl>,

    /// Comma-separated `name|rpcURL` canary builders to monitor.
    #[arg(
        long,
        env = "RPC_COLLECTOR_CANARY_BUILDERS",
        default_value = "",
        hide_default_value = true,
        hide_env_values = true
    )]
    pub canary_builders: CanaryBuilders,

    /// Interval between polls of each canary builder, in milliseconds.
    #[arg(
        long = "poll-shadow-builder-ms",
        env = "RPC_COLLECTOR_POLL_SHADOW_BUILDER_INTERVAL_MS",
        default_value = "2000",
        value_parser = RpcCollectorArgs::parse_poll_interval
    )]
    pub poll_shadow_builder_interval: Duration,

    /// Age past which a canary builder's latest block counts as stalled, in milliseconds.
    #[arg(
        long = "shadow-builder-grace-period-ms",
        env = "RPC_COLLECTOR_SHADOW_BUILDER_GRACE_PERIOD_MS",
        default_value = "120000",
        value_parser = RpcCollectorArgs::parse_millis
    )]
    pub shadow_builder_grace_period: Duration,

    /// `StatsD` destination.
    #[command(flatten)]
    pub statsd: StatsdArgs,
}

impl RpcCollectorArgs {
    /// Parses arguments and the environment. Errors never repeat a rejected value, because URLs
    /// can carry credentials.
    pub fn try_parse_redacted<I, T>(args: I) -> Result<Self, clap::Error>
    where
        I: IntoIterator<Item = T>,
        T: Into<OsString> + Clone,
    {
        Self::try_parse_from(args).map_err(|mut error| {
            if error.get(ContextKind::InvalidValue).is_some() {
                error.insert(
                    ContextKind::InvalidValue,
                    ContextValue::String("[redacted]".to_string()),
                );
            }
            error
        })
    }

    /// Selects where output proposals are read from, preferring the dispute game factory. The
    /// factory needs a game type, because a wrong guess would report the last game of a type that
    /// is no longer in use.
    pub fn output_source(&self) -> anyhow::Result<OutputSource> {
        if let Some(factory) = self.dispute_game_factory_address.0 {
            let game_type = self
                .dispute_game_type
                .0
                .context("--dispute-game-type is required with --dispute-game-factory-address")?;
            return Ok(OutputSource::DisputeGameFactory { factory, game_type });
        }
        self.output_oracle_address
            .0
            .map(OutputSource::OutputOracle)
            .context("either --dispute-game-factory-address or --output-oracle-address is required")
    }

    /// Parses a duration in milliseconds.
    pub fn parse_millis(value: &str) -> anyhow::Result<Duration> {
        Ok(Duration::from_millis(value.trim().parse()?))
    }

    /// Parses a nonzero duration in milliseconds.
    pub fn parse_poll_interval(value: &str) -> anyhow::Result<Duration> {
        let interval = Self::parse_millis(value)?;
        ensure!(!interval.is_zero(), "poll interval must be greater than zero");
        Ok(interval)
    }
}

#[cfg(test)]
mod tests {
    use alloy_primitives::{address, bytes};
    use rstest::rstest;

    use super::*;
    use crate::test_utils::TestArgs;

    #[test]
    fn list_accepts_quoted_multiline_blocks() {
        let value = "\"\n  metric.one|0x1234567890123456789012345678901234567890|0xabcdef,\n  metric.two|0x0987654321098765432109876543210987654321|,\n\"";
        let List(calls) = value.parse::<List<ContractBalanceCall>>().unwrap();
        assert_eq!(
            calls,
            [
                ContractBalanceCall {
                    metric: "metric.one".to_string(),
                    address: address!("1234567890123456789012345678901234567890"),
                    calldata: bytes!("abcdef"),
                },
                ContractBalanceCall {
                    metric: "metric.two".to_string(),
                    address: address!("0987654321098765432109876543210987654321"),
                    calldata: Bytes::new(),
                },
            ]
        );
    }

    #[rstest]
    #[case("", &[])]
    #[case(" , \"\" ,", &[])]
    #[case("http://a:8545, \"http://b:8545\",", &["http://a:8545", "http://b:8545"])]
    fn list_drops_empty_entries(#[case] value: &str, #[case] expected: &[&str]) {
        assert_eq!(value.parse::<List<String>>().unwrap().0, expected);
    }

    #[rstest]
    #[case("invalid-format")]
    #[case("metric|0x1234567890123456789012345678901234567890")]
    #[case("metric|0x1234|0xabcdef")]
    #[case("metric|0x1234567890123456789012345678901234567890|0xzz")]
    #[case("|0x1234567890123456789012345678901234567890|0xabcdef")]
    #[case("metric|0x1234567890123456789012345678901234567890|0xab|0xcd")]
    fn rejects_malformed_contract_balance_calls(#[case] value: &str) {
        value.parse::<ContractBalanceCall>().unwrap_err();
    }

    #[test]
    fn canary_builders_accept_the_deprecated_third_field() {
        let CanaryBuilders(builders) =
            "rc|https://rc.example.com:8545|wss://rc.example.com:1111,tip|https://tip.example.com"
                .parse()
                .unwrap();
        let summary: Vec<_> = builders
            .iter()
            .map(|b| (b.name.as_str(), b.rpc_url.as_str(), b.has_ignored_field))
            .collect();
        assert_eq!(
            summary,
            [
                ("rc", "https://rc.example.com:8545", true),
                ("tip", "https://tip.example.com", false),
            ]
        );
    }

    #[rstest]
    #[case("rc")]
    #[case("|https://rc.example.com")]
    #[case("rc|")]
    #[case("a|https://rc.example.com|c|d")]
    #[case("rc|https://a.example.com,rc|https://b.example.com")]
    fn rejects_malformed_canary_builders(#[case] value: &str) {
        value.parse::<CanaryBuilders>().unwrap_err();
    }

    #[test]
    fn empty_optional_values_are_unset() {
        let args = TestArgs::parse(&[
            "--fee-disburser-address=",
            "--balance-tracker-address=",
            "--snapshots-s3-bucket=",
            "--snapshots-v2-api-url=",
            "--snapshots-v2-network=",
            "--external-nodes-url=",
            "--canary-builders=",
            "--l1-contract-balance-calls=",
        ]);
        assert_eq!(args.fee_disburser_address, Optional(None));
        assert_eq!(args.balance_tracker_address, Optional(None));
        assert_eq!(args.snapshots_s3_buckets, List(vec![]));
        assert_eq!(args.snapshots_v2_api_url, Optional(None));
        assert_eq!(args.snapshots_v2_network, Optional(None));
        assert_eq!(args.external_nodes_url, List(vec![]));
        assert_eq!(args.canary_builders, CanaryBuilders(vec![]));
        assert_eq!(args.l1_contract_balance_calls, List(vec![]));
    }

    #[test]
    fn shadow_builder_defaults() {
        let args = TestArgs::parse(&[]);
        assert_eq!(args.poll_shadow_builder_interval, Duration::from_secs(2));
        assert_eq!(args.shadow_builder_grace_period, Duration::from_secs(120));
    }

    #[test]
    fn output_source_prefers_the_dispute_game_factory() {
        let factory = "--dispute-game-factory-address=0x1111111111111111111111111111111111111111";
        let oracle = "--output-oracle-address=0x2222222222222222222222222222222222222222";
        assert_eq!(
            TestArgs::parse(&[factory, "--dispute-game-type=621", oracle]).output_source().unwrap(),
            OutputSource::DisputeGameFactory {
                factory: Address::repeat_byte(0x11),
                game_type: 621
            }
        );
        assert_eq!(
            TestArgs::parse(&[oracle]).output_source().unwrap(),
            OutputSource::OutputOracle(Address::repeat_byte(0x22))
        );
        TestArgs::parse(&[]).output_source().unwrap_err();
    }

    #[rstest]
    #[case::missing(&[])]
    #[case::empty(&["--dispute-game-type="])]
    fn a_dispute_game_factory_requires_a_game_type(#[case] game_type: &[&str]) {
        let factory = "--dispute-game-factory-address=0x1111111111111111111111111111111111111111";
        let oracle = "--output-oracle-address=0x2222222222222222222222222222222222222222";
        let args = TestArgs::parse(&[&[factory, oracle], game_type].concat());
        let error = args.output_source().unwrap_err().to_string();
        assert!(error.contains("--dispute-game-type"), "{error}");
    }

    #[rstest]
    #[case("--l2-sequencer=ftp://example.com/secret-key")]
    #[case("--external-nodes-url=https://example.com,example.com/secret-key")]
    #[case("--canary-builders=example.com/secret-key")]
    #[case("--poll-l1-ms=0")]
    fn invalid_values_are_rejected_without_being_repeated(#[case] arg: &str) {
        let error = TestArgs::try_parse(&[arg]).unwrap_err().to_string();
        assert!(error.contains(arg.split('=').next().unwrap()), "{error}");
        assert!(!error.contains("secret-key"), "{error}");
    }

    #[test]
    fn debug_output_hides_credentials() {
        let args = TestArgs::parse(&["--external-nodes-url=https://example.com/secret-key"]);
        assert!(!format!("{args:?}").contains("secret-key"));
    }
}
