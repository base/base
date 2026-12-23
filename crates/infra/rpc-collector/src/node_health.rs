use std::time::Duration;

use alloy_consensus::BlockHeader;
use alloy_network::{Ethereum, Network};
use alloy_provider::RootProvider;
use base_common_network::Base;
use futures::future::join_all;
use tokio::time::MissedTickBehavior;
use tokio_util::sync::CancellationToken;
use tracing::{debug, error, warn};

use crate::{MetricNames, Metrics, Rpc, RpcCollectorArgs, RpcUrl, UnixTime};

/// An RPC node to health check.
#[derive(Debug, Clone)]
pub struct Node<N: Network> {
    provider: RootProvider<N>,
    rpc_url: RpcUrl,
    url_tag: String,
    provider_tag: Option<&'static str>,
}

impl<N: Network> Node<N> {
    /// Creates a node reported as `url_tag`, and as `provider_tag` if set.
    pub fn connect(
        rpc_url: &RpcUrl,
        url_tag: String,
        provider_tag: Option<&'static str>,
    ) -> anyhow::Result<Self> {
        let provider = Rpc::connect(rpc_url, Rpc::PROBE_TIMEOUT)?;
        Ok(Self { provider, rpc_url: rpc_url.clone(), url_tag, provider_tag })
    }
}

/// Polls the head of every node of a chain and reports whether it is recent. With a sequencer, it
/// also reports how far each node is behind it.
#[derive(Debug)]
pub struct NodeHealthChecker<N: Network> {
    layer: &'static str,
    nodes: Vec<Node<N>>,
    sequencer: Option<Node<N>>,
    poll_interval: Duration,
    grace_period: Duration,
    metrics: Metrics,
}

impl NodeHealthChecker<Ethereum> {
    /// Creates the checker of the configured L1 nodes.
    pub fn l1(args: &RpcCollectorArgs, metrics: Metrics) -> anyhow::Result<Self> {
        let nodes = args.l1_nodes.0.iter().map(|url| Node::connect(url, url.origin(), None));
        Ok(Self {
            layer: "L1",
            nodes: nodes.collect::<Result<_, _>>()?,
            sequencer: None,
            poll_interval: args.poll_health_check_interval,
            grace_period: args.l1_nodes_grace_period,
            metrics,
        })
    }
}

impl NodeHealthChecker<Base> {
    /// Creates the checker of the configured L2 nodes, internal ones first.
    pub fn l2(args: &RpcCollectorArgs, metrics: Metrics) -> anyhow::Result<Self> {
        let internal =
            args.l2_nodes.0.iter().map(|url| Node::connect(url, url.origin(), Some("internal")));
        let external = args
            .external_nodes_url
            .0
            .iter()
            .map(|url| Node::connect(url, url.host().to_string(), Some("external")));
        Ok(Self {
            layer: "L2",
            nodes: internal.chain(external).collect::<Result<_, _>>()?,
            sequencer: Some(Node::connect(&args.l2_sequencer, args.l2_sequencer.origin(), None)?),
            poll_interval: args.poll_health_check_interval,
            grace_period: args.l2_nodes_grace_period,
            metrics,
        })
    }
}

impl<N: Network> NodeHealthChecker<N> {
    /// Polls until cancelled.
    pub async fn run(self, cancel: CancellationToken) -> anyhow::Result<()> {
        let mut ticker = tokio::time::interval(self.poll_interval);
        ticker.set_missed_tick_behavior(MissedTickBehavior::Delay);
        let polls = async {
            loop {
                ticker.tick().await;
                self.poll().await;
            }
        };
        cancel.run_until_cancelled(polls).await;
        Ok(())
    }

    /// Checks all nodes concurrently. A failure to read the sequencer skips them.
    pub async fn poll(&self) {
        let mut sequencer_head = None;
        if let Some(sequencer) = &self.sequencer {
            let Some(header) = self.latest_header(sequencer).await else { return };
            let tags = [("url", sequencer.url_tag.as_str()), ("layer", self.layer)];
            let number = header.number();
            self.metrics.gauge(MetricNames::SEQUENCER_LATEST_BLOCK, number as f64, &tags);
            self.metrics.gauge(
                MetricNames::SEQUENCER_LATEST_TIME,
                header.timestamp() as f64,
                &tags,
            );
            sequencer_head = Some((&sequencer.rpc_url, number));
        }
        join_all(self.nodes.iter().map(|node| self.check(node, sequencer_head))).await;
    }

    /// Checks one node, given the URL and latest block of the sequencer if there is one.
    pub async fn check(&self, node: &Node<N>, sequencer_head: Option<(&RpcUrl, u64)>) {
        let Some(header) = self.latest_header(node).await else { return };
        let number = header.number();
        let tags = [("url", node.url_tag.as_str()), ("layer", self.layer)];

        let mut number_tags = tags.to_vec();
        number_tags.extend(node.provider_tag.map(|provider| ("provider", provider)));
        self.metrics.gauge(MetricNames::NODE_LATEST_BLOCK, number as f64, &number_tags);
        self.metrics.gauge(MetricNames::NODE_LATEST_TIME, header.timestamp() as f64, &tags);

        if let Some((url, head)) = sequencer_head
            && *url != node.rpc_url
        {
            let delta = head as f64 - number as f64;
            self.metrics.gauge(MetricNames::NODE_SEQUENCER_DELTA, delta, &tags);
        }

        let age = UnixTime::age_seconds(header.timestamp());
        if age > self.grace_period.as_secs_f64() {
            self.metrics.count(MetricNames::NODE_STALL, 1, &tags);
            warn!(layer = self.layer, node = %node.url_tag, block = number, age_seconds = age, "node is stalled");
        } else {
            self.metrics.gauge(MetricNames::NODE_HEALTHY, number as f64, &tags);
            debug!(layer = self.layer, node = %node.url_tag, block = number, "node is healthy");
        }
    }

    /// Reads the head of a node, reporting a failure.
    pub async fn latest_header(&self, node: &Node<N>) -> Option<N::HeaderResponse> {
        let error = match Rpc::latest_header(&node.provider).await {
            Ok(header) => return Some(header),
            Err(error) => error,
        };
        error!(layer = self.layer, node = %node.url_tag, error = %error, "failed to fetch latest block");
        let metric = if Rpc::is_rate_limited(&error) {
            MetricNames::NODE_RATE_LIMITED
        } else {
            MetricNames::NODE_ERROR
        };
        self.metrics.count(metric, 1, &[("url", &node.url_tag), ("layer", self.layer)]);
        None
    }
}

#[cfg(test)]
mod tests {
    use alloy_transport::mock::Asserter;
    use rstest::rstest;

    use super::*;
    use crate::test_utils::{MetricsCapture, MockRpc, TestArgs, TestBlock};

    const NODE: &str = "url:https://node.example.com,layer:L2";
    const SEQUENCER: &str = "url:https://sequencer.example.com,layer:L2";

    fn node(url: &str, provider_tag: Option<&'static str>, asserter: &Asserter) -> Node<Base> {
        let rpc_url: RpcUrl = url.parse().unwrap();
        Node {
            provider: MockRpc::provider(asserter),
            url_tag: rpc_url.origin(),
            rpc_url,
            provider_tag,
        }
    }

    /// Checker of one node behind a sequencer at block 8, which is polled first.
    fn checker(node_url: &str, asserter: &Asserter, metrics: Metrics) -> NodeHealthChecker<Base> {
        asserter.push_success(&TestBlock::empty(8, 1_700_000_000));
        NodeHealthChecker {
            layer: "L2",
            nodes: vec![node(node_url, Some("internal"), asserter)],
            sequencer: Some(node("https://sequencer.example.com/key", None, asserter)),
            poll_interval: Duration::from_secs(1),
            grace_period: Duration::from_secs(10),
            metrics,
        }
    }

    fn sequencer_lines() -> [String; 2] {
        [
            format!("base.sequencer.latest.num:8|g|#{SEQUENCER}"),
            format!("base.sequencer.latest.time:1700000000|g|#{SEQUENCER}"),
        ]
    }

    #[rstest]
    #[case::behind(7, 1)]
    #[case::ahead(10, -2)]
    #[tokio::test]
    async fn reports_healthy_nodes_and_their_signed_delta(#[case] number: u64, #[case] delta: i64) {
        let (asserter, capture) = (Asserter::new(), MetricsCapture::new());
        let checker = checker("https://node.example.com/key", &asserter, capture.metrics.clone());
        let now = UnixTime::now().as_secs();
        asserter.push_success(&TestBlock::empty(number, now));
        checker.poll().await;

        let lines = capture.lines();
        assert_eq!(lines[..2], sequencer_lines());
        assert_eq!(
            lines[2..],
            [
                format!("base.node.latest.num:{number}|g|#{NODE},provider:internal"),
                format!("base.node.latest.time:{now}|g|#{NODE}"),
                format!("base.node.sequencer.delta:{delta}|g|#{NODE}"),
                format!("base.node.healthy:{number}|g|#{NODE}"),
            ]
        );
        for request in asserter.take_requests() {
            assert_eq!(request.method(), "eth_getBlockByNumber");
            assert_eq!(request.params().unwrap().get(), r#"["latest",false]"#);
        }
    }

    #[tokio::test]
    async fn counts_stalled_nodes() {
        let (asserter, capture) = (Asserter::new(), MetricsCapture::new());
        let checker = checker("https://node.example.com", &asserter, capture.metrics.clone());
        asserter.push_success(&TestBlock::empty(7, UnixTime::now().as_secs() - 120));
        checker.poll().await;

        let lines = capture.lines();
        assert_eq!(lines.last().unwrap(), &format!("base.node.stall:1|c|#{NODE}"));
        assert!(!lines.iter().any(|line| line.starts_with("base.node.healthy")));
    }

    #[tokio::test]
    async fn omits_the_delta_of_the_sequencer_itself() {
        let (asserter, capture) = (Asserter::new(), MetricsCapture::new());
        let checker =
            checker("https://sequencer.example.com/key", &asserter, capture.metrics.clone());
        asserter.push_success(&TestBlock::empty(8, UnixTime::now().as_secs()));
        checker.poll().await;

        let lines = capture.lines();
        assert_eq!(lines.last().unwrap(), &format!("base.node.healthy:8|g|#{SEQUENCER}"));
        assert!(!lines.iter().any(|line| line.starts_with("base.node.sequencer.delta")));
    }

    #[rstest]
    #[case::unavailable(503, "base.node.error")]
    #[case::rate_limited(429, "base.node.ratelimited")]
    #[tokio::test]
    async fn counts_failed_requests(#[case] status: u16, #[case] metric: &str) {
        let (asserter, capture) = (Asserter::new(), MetricsCapture::new());
        let mut checker = checker("https://node.example.com", &asserter, capture.metrics.clone());
        checker.nodes[0].provider = MockRpc::failing(status).await;
        checker.poll().await;
        assert_eq!(capture.lines()[2..], [format!("{metric}:1|c|#{NODE}")]);
    }

    #[tokio::test]
    async fn a_sequencer_failure_skips_the_nodes() {
        let (asserter, capture) = (Asserter::new(), MetricsCapture::new());
        let mut checker = checker("https://node.example.com", &asserter, capture.metrics.clone());
        let unavailable = Asserter::new();
        unavailable.push_success(&None::<()>);
        checker.sequencer = Some(node("https://sequencer.example.com", None, &unavailable));
        checker.poll().await;
        assert_eq!(capture.lines(), [format!("base.node.error:1|c|#{SEQUENCER}")]);
        assert!(asserter.take_requests().is_empty());
    }

    #[tokio::test]
    async fn l1_nodes_have_no_provider_tag_or_delta() {
        let (asserter, capture) = (Asserter::new(), MetricsCapture::new());
        let args = TestArgs::parse(&["--l1-nodes=https://node.example.com:8545/key"]);
        let mut checker = NodeHealthChecker::l1(&args, capture.metrics.clone()).unwrap();
        checker.nodes[0].provider = MockRpc::provider(&asserter);
        let now = UnixTime::now().as_secs();
        asserter.push_success(&TestBlock::empty(7, now));
        checker.poll().await;

        let tags = "url:https://node.example.com:8545,layer:L1";
        assert_eq!(
            capture.lines(),
            [
                format!("base.node.latest.num:7|g|#{tags}"),
                format!("base.node.latest.time:{now}|g|#{tags}"),
                format!("base.node.healthy:7|g|#{tags}"),
            ]
        );
    }

    #[test]
    fn l2_nodes_are_internal_then_external() {
        let args = TestArgs::parse(&[
            "--l2-nodes=http://a.example.com:8545,http://b.example.com:8545",
            "--external-nodes-url=https://external.example.com/key",
        ]);
        let checker = NodeHealthChecker::l2(&args, MetricsCapture::new().metrics).unwrap();
        let tags: Vec<_> =
            checker.nodes.iter().map(|node| (node.url_tag.as_str(), node.provider_tag)).collect();
        assert_eq!(
            tags,
            [
                ("http://a.example.com:8545", Some("internal")),
                ("http://b.example.com:8545", Some("internal")),
                ("external.example.com", Some("external")),
            ]
        );
    }
}
