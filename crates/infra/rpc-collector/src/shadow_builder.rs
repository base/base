use std::time::Duration;

use alloy_consensus::BlockHeader;
use alloy_provider::RootProvider;
use base_common_network::Base;
use tokio::time::MissedTickBehavior;
use tokio_util::sync::CancellationToken;
use tracing::{debug, error, warn};

use crate::{CanaryBuilder, MetricNames, Metrics, Rpc, UnixTime};

/// Reports whether a shadow builder, a node that builds its own blocks while following the
/// canonical chain, is alive.
///
/// It is not compared with the canonical chain, because its head diverges from it by design.
#[derive(Debug)]
pub struct ShadowBuilderMonitor {
    canary: String,
    url_tag: String,
    provider: RootProvider<Base>,
    poll_interval: Duration,
    grace_period: Duration,
    metrics: Metrics,
}

impl ShadowBuilderMonitor {
    /// Creates a monitor of `builder`, which `provider` connects to.
    pub fn new(
        builder: &CanaryBuilder,
        provider: RootProvider<Base>,
        poll_interval: Duration,
        grace_period: Duration,
        metrics: Metrics,
    ) -> Self {
        Self {
            canary: builder.name.clone(),
            url_tag: builder.rpc_url.origin(),
            provider,
            poll_interval,
            grace_period,
            metrics,
        }
    }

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

    /// Samples the head of the builder once.
    pub async fn poll(&self) {
        let tags =
            [("canary", self.canary.as_str()), ("url", self.url_tag.as_str()), ("node", "shadow")];
        let header = match Rpc::latest_header(&self.provider).await {
            Ok(header) => header,
            Err(error) => {
                let metric = if Rpc::is_rate_limited(&error) {
                    MetricNames::SHADOW_BUILDER_RATE_LIMITED
                } else {
                    MetricNames::SHADOW_BUILDER_ERROR
                };
                self.metrics.count(metric, 1, &tags);
                error!(canary = %self.canary, error = %error, "failed to fetch shadow builder head");
                return;
            }
        };

        let number = header.number();
        let lag = UnixTime::age_seconds(header.timestamp());
        self.metrics.gauge(MetricNames::SHADOW_BUILDER_LATEST_BLOCK, number as f64, &tags);
        self.metrics.gauge(
            MetricNames::SHADOW_BUILDER_LATEST_TIME,
            header.timestamp() as f64,
            &tags,
        );
        self.metrics.gauge(MetricNames::SHADOW_BUILDER_LAG_SECONDS, lag, &tags);

        if lag > self.grace_period.as_secs_f64() {
            self.metrics.count(MetricNames::SHADOW_BUILDER_STALL, 1, &tags);
            warn!(canary = %self.canary, block = number, lag_seconds = lag, "shadow builder is stalled");
        } else {
            self.metrics.gauge(MetricNames::SHADOW_BUILDER_HEALTHY, number as f64, &tags);
            debug!(canary = %self.canary, block = number, lag_seconds = lag, "sampled shadow builder");
        }
    }
}

#[cfg(test)]
mod tests {
    use alloy_transport::mock::Asserter;
    use rstest::rstest;

    use super::*;
    use crate::test_utils::{MetricsCapture, MockRpc, TestBlock};

    const TAGS: &str = "canary:rc,url:http://builder.example.com:8545,node:shadow";

    async fn poll(provider: RootProvider<Base>) -> Vec<String> {
        let capture = MetricsCapture::new();
        ShadowBuilderMonitor::new(
            &"rc|http://builder.example.com:8545/key".parse().unwrap(),
            provider,
            Duration::from_secs(1),
            Duration::from_secs(10),
            capture.metrics.clone(),
        )
        .poll()
        .await;
        capture.lines()
    }

    #[rstest]
    #[case::healthy(2, "base.shadow.builder.healthy:100|g")]
    #[case::stalled(300, "base.shadow.builder.stall:1|c")]
    #[tokio::test]
    async fn reports_the_head_and_its_state(#[case] age: u64, #[case] state: &str) {
        let asserter = Asserter::new();
        let timestamp = UnixTime::now().as_secs() - age;
        asserter.push_success(&TestBlock::empty(100, timestamp));

        let lines = poll(MockRpc::provider(&asserter)).await;
        let [number, time, lag, last] = &lines[..] else { panic!("{lines:?}") };
        assert_eq!(number, &format!("base.shadow.builder.latest.num:100|g|#{TAGS}"));
        assert_eq!(time, &format!("base.shadow.builder.latest.time:{timestamp}|g|#{TAGS}"));
        assert_eq!(last, &format!("{state}|#{TAGS}"));

        let lag = lag.strip_prefix("base.shadow.builder.lag.seconds:").unwrap();
        let lag: f64 = lag.strip_suffix(&format!("|g|#{TAGS}")).unwrap().parse().unwrap();
        assert!((lag - age as f64).abs() < 5.0, "{lag}");
    }

    #[rstest]
    #[case::unavailable(503, "base.shadow.builder.error")]
    #[case::rate_limited(429, "base.shadow.builder.ratelimited")]
    #[tokio::test]
    async fn counts_failed_requests(#[case] status: u16, #[case] metric: &str) {
        assert_eq!(poll(MockRpc::failing(status).await).await, [format!("{metric}:1|c|#{TAGS}")]);
    }
}
