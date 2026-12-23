use std::{
    collections::BTreeMap,
    io,
    net::{Ipv4Addr, UdpSocket},
    os::unix::net::UnixDatagram,
    panic::RefUnwindSafe,
    str::FromStr,
    sync::Arc,
    time::Duration,
};

use anyhow::Context;
use cadence::{
    BufferedUdpMetricSink, BufferedUnixMetricSink, Counted, Gauged, Histogrammed, MetricBuilder,
    MetricSink, NopMetricSink, QueuingMetricSink, StatsdClient,
};
use clap::Args;
use tokio_util::sync::{CancellationToken, DropGuard};
use tracing::{debug, info, warn};

/// Tags added to every metric, written as a JSON object of strings.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct DefaultTags(pub BTreeMap<String, String>);

impl FromStr for DefaultTags {
    type Err = serde_json::Error;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        if value.trim().is_empty() {
            return Ok(Self::default());
        }
        serde_json::from_str(value).map(Self)
    }
}

/// Where metrics are sent and how they are tagged.
#[derive(Debug, Clone, Args)]
pub struct StatsdArgs {
    /// `StatsD` address, as `host:port` or `unix:///path/to/socket`. Empty disables metrics.
    #[arg(long, env = "STATSD_ADDRESS")]
    pub statsd_address: Option<String>,

    /// Datadog agent host, used with port 8125 when no `StatsD` address is set.
    #[arg(long, env = "DD_AGENT_HOST")]
    pub dd_agent_host: Option<String>,

    /// JSON object of tags added to every metric.
    #[arg(long, env = "STATSD_DEFAULT_TAGS", default_value = "", hide_default_value = true)]
    pub statsd_default_tags: DefaultTags,
}

impl StatsdArgs {
    /// Port the Datadog agent listens on.
    pub const DEFAULT_PORT: u16 = 8125;

    /// Resolves the destination address.
    pub fn address(&self) -> String {
        self.statsd_address.clone().unwrap_or_else(|| {
            let host = self.dd_agent_host.as_deref().filter(|host| !host.is_empty());
            let host = host.map_or_else(|| Ipv4Addr::LOCALHOST.to_string(), str::to_string);
            format!("{host}:{}", Self::DEFAULT_PORT)
        })
    }
}

/// Tells when the queue's thread has sent all metrics and dropped the sink it writes to.
#[derive(Debug)]
pub struct ClosingSink<S> {
    /// Sends what it still buffers when dropped, so it must be declared before the guard.
    pub sink: S,
    /// Cancels its token when dropped.
    pub closed: DropGuard,
}

impl<S: MetricSink> MetricSink for ClosingSink<S> {
    fn emit(&self, metric: &str) -> io::Result<usize> {
        self.sink.emit(metric)
    }

    fn flush(&self) -> io::Result<()> {
        self.sink.flush()
    }
}

/// Emits `DogStatsD` metrics without blocking. Failures to send never reach the caller.
#[derive(Debug, Clone)]
pub struct Metrics {
    client: Arc<StatsdClient>,
    closed: CancellationToken,
}

impl Metrics {
    /// Largest datagram sent, matching the Datadog agent's default receive buffer.
    pub const MAX_DATAGRAM_BYTES: usize = 8192;
    /// Metrics queued for the sending thread before new ones are dropped.
    pub const QUEUE_CAPACITY: usize = 65_536;
    /// Longest a metric waits for its datagram to fill up.
    pub const FLUSH_INTERVAL: Duration = Duration::from_secs(2);
    /// Longest a Unix socket write waits for a slow agent.
    pub const UNIX_WRITE_TIMEOUT: Duration = Duration::from_millis(100);
    /// Longest [`Self::close`] waits for the remaining metrics to be sent.
    pub const CLOSE_TIMEOUT: Duration = Duration::from_secs(2);

    /// Creates an emitter for the configured destination.
    pub fn connect(args: &StatsdArgs) -> anyhow::Result<Self> {
        let address = args.address();
        if address.is_empty() {
            warn!("metrics are disabled by an empty StatsD address");
            return Ok(Self::with_sink(NopMetricSink, &args.statsd_default_tags));
        }

        let tags = &args.statsd_default_tags;
        let metrics = if let Some(path) = address.strip_prefix("unix://") {
            let socket = UnixDatagram::unbound().context("failed to create StatsD socket")?;
            socket.set_write_timeout(Some(Self::UNIX_WRITE_TIMEOUT))?;
            Self::with_queue(
                BufferedUnixMetricSink::with_capacity(path, socket, Self::MAX_DATAGRAM_BYTES),
                tags,
            )
        } else {
            let socket = UdpSocket::bind((Ipv4Addr::UNSPECIFIED, 0))
                .context("failed to create StatsD socket")?;
            socket.set_nonblocking(true)?;
            Self::with_queue(
                BufferedUdpMetricSink::with_capacity(
                    address.as_str(),
                    socket,
                    Self::MAX_DATAGRAM_BYTES,
                )
                .with_context(|| format!("invalid StatsD address {address}"))?,
                tags,
            )
        };
        info!(address = %address, "sending metrics to StatsD");
        Ok(metrics)
    }

    /// Like [`Self::with_sink`], but writes to `sink` from a separate thread.
    pub fn with_queue<S>(sink: S, tags: &DefaultTags) -> Self
    where
        S: MetricSink + Send + Sync + RefUnwindSafe + 'static,
    {
        let closed = CancellationToken::new();
        let sink = ClosingSink { sink, closed: closed.clone().drop_guard() };
        let queue = QueuingMetricSink::with_capacity(sink, Self::QUEUE_CAPACITY);
        Self { closed, ..Self::with_sink(queue, tags) }
    }

    /// Creates an emitter that adds `tags` to every metric written to `sink`.
    pub fn with_sink<S>(sink: S, tags: &DefaultTags) -> Self
    where
        S: MetricSink + Send + Sync + RefUnwindSafe + 'static,
    {
        let builder = StatsdClient::builder("", sink)
            .with_error_handler(|error| debug!(error = %error, "dropped metric"));
        let builder =
            tags.0.iter().fold(builder, |builder, (key, value)| builder.with_tag(key, value));
        // Without a queue nothing is left to send on close.
        let closed = CancellationToken::new();
        closed.cancel();
        Self { client: Arc::new(builder.build()), closed }
    }

    /// Sets a gauge.
    pub fn gauge(&self, name: &str, value: f64, tags: &[(&str, &str)]) {
        Self::send(self.client.gauge_with_tags(name, value), tags);
    }

    /// Adds to a counter.
    pub fn count(&self, name: &str, value: i64, tags: &[(&str, &str)]) {
        Self::send(self.client.count_with_tags(name, value), tags);
    }

    /// Adds a sample to a histogram.
    pub fn histogram(&self, name: &str, value: f64, tags: &[(&str, &str)]) {
        Self::send(self.client.histogram_with_tags(name, value), tags);
    }

    /// Tags and sends one metric.
    pub fn send<'a, T>(metric: MetricBuilder<'a, '_, T>, tags: &[(&'a str, &'a str)])
    where
        T: cadence::Metric + From<String>,
    {
        tags.iter().fold(metric, |metric, (key, value)| metric.with_tag(key, value)).send();
    }

    /// Flushes partly filled datagrams periodically until cancelled.
    pub async fn run_flusher(self, cancel: CancellationToken) -> anyhow::Result<()> {
        while cancel.run_until_cancelled(tokio::time::sleep(Self::FLUSH_INTERVAL)).await.is_some() {
            let client = Arc::clone(&self.client);
            // A Unix socket write can block for `UNIX_WRITE_TIMEOUT`.
            if let Err(error) = tokio::task::spawn_blocking(move || client.flush()).await? {
                warn!(error = %error, "failed to send metrics");
            }
        }
        Ok(())
    }

    /// Sends everything still queued or buffered, for up to [`Self::CLOSE_TIMEOUT`]. All other
    /// clones must be dropped first. Flushing instead would miss metrics that are still queued.
    pub async fn close(self) {
        let closed = self.closed.clone();
        drop(self);
        if tokio::time::timeout(Self::CLOSE_TIMEOUT, closed.cancelled()).await.is_err() {
            warn!("timed out sending the last metrics");
        }
    }
}

#[cfg(test)]
mod tests {
    use rstest::rstest;

    use super::*;
    use crate::test_utils::MetricsCapture;

    fn args(address: Option<&str>, host: Option<&str>) -> StatsdArgs {
        StatsdArgs {
            statsd_address: address.map(str::to_string),
            dd_agent_host: host.map(str::to_string),
            statsd_default_tags: r#"{"env":"test"}"#.parse().unwrap(),
        }
    }

    #[rstest]
    #[case(None, None, "127.0.0.1:8125")]
    #[case(None, Some(""), "127.0.0.1:8125")]
    #[case(None, Some("agent.example.com"), "agent.example.com:8125")]
    #[case(Some("unix:///run/dsd.socket"), Some("agent.example.com"), "unix:///run/dsd.socket")]
    #[case(Some(""), Some("agent.example.com"), "")]
    fn resolves_address(
        #[case] address: Option<&str>,
        #[case] host: Option<&str>,
        #[case] expected: &str,
    ) {
        assert_eq!(args(address, host).address(), expected);
    }

    #[test]
    fn formats_metric_types_and_tags() {
        let capture = MetricsCapture::new();
        capture.metrics.gauge("g", 1e18, &[]);
        capture.metrics.gauge("g", -3.5, &[("url", "http://a:1"), ("layer", "L2")]);
        capture.metrics.count("c", 0, &[]);
        capture.metrics.histogram("h", 1e-9, &[]);
        assert_eq!(
            capture.lines(),
            [
                "g:1000000000000000000|g",
                "g:-3.5|g|#url:http://a:1,layer:L2",
                "c:0|c",
                "h:0.000000001|h",
            ]
        );
    }

    #[rstest]
    #[case("[]")]
    #[case("{\"a\":1}")]
    fn rejects_malformed_default_tags(#[case] value: &str) {
        value.parse::<DefaultTags>().unwrap_err();
    }

    #[tokio::test]
    async fn delivers_tagged_metrics_over_udp() {
        let agent = tokio::net::UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let address = agent.local_addr().unwrap().to_string();
        let metrics = Metrics::connect(&args(Some(&address), None)).unwrap();
        assert_delivered(metrics, async |buffer| agent.recv(buffer).await.unwrap()).await;
    }

    #[tokio::test]
    async fn delivers_tagged_metrics_over_unix_socket() {
        let path = std::env::temp_dir().join(format!("rpc-collector-{}.sock", std::process::id()));
        let _ = std::fs::remove_file(&path);
        let agent = tokio::net::UnixDatagram::bind(&path).unwrap();
        let address = format!("unix://{}", path.display());
        let metrics = Metrics::connect(&args(Some(&address), None)).unwrap();
        assert_delivered(metrics, async |buffer| agent.recv(buffer).await.unwrap()).await;
        std::fs::remove_file(&path).unwrap();
    }

    /// Checks delivery by the periodic flush and then on close.
    async fn assert_delivered(metrics: Metrics, receive: impl AsyncFn(&mut [u8]) -> usize) {
        let assert_received = async || {
            let mut buffer = [0; Metrics::MAX_DATAGRAM_BYTES];
            let length =
                tokio::time::timeout(Duration::from_secs(10), receive(&mut buffer)).await.unwrap();
            assert_eq!(&buffer[..length], b"c:1|c|#env:test,k:v\n");
        };
        let cancel = CancellationToken::new();
        let flusher = tokio::spawn(metrics.clone().run_flusher(cancel.clone()));
        metrics.count("c", 1, &[("k", "v")]);
        assert_received().await;
        cancel.cancel();
        flusher.await.unwrap().unwrap();

        metrics.count("c", 1, &[("k", "v")]);
        metrics.close().await;
        assert_received().await;
    }
}
