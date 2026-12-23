use std::time::Duration;

use anyhow::{Context, ensure};
use futures::future::{join, join_all};
use reqwest::{Client, Response, StatusCode, header::CONTENT_LENGTH};
use serde::Deserialize;
use tokio::time::MissedTickBehavior;
use tokio_util::sync::CancellationToken;
use tracing::{debug, error};
use url::Url;

use crate::{HttpTransport, MetricNames, Metrics, RpcCollectorArgs, UnixTime};

/// Snapshot listed by the v2 API.
#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
#[serde(default)]
pub struct V2Snapshot {
    /// Network the snapshot belongs to.
    pub network: String,
    /// Creation time as a Unix timestamp in decimal.
    pub timestamp: String,
    /// Parts that can be downloaded separately.
    pub components: Vec<V2Component>,
}

/// Part of a v2 snapshot.
#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
#[serde(default)]
pub struct V2Component {
    /// Name identifying the kind of data.
    pub name: String,
    /// Size in bytes.
    pub size: u64,
}

/// Download size in bytes of each node profile.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ProfileSizes {
    /// State and headers.
    pub minimal: f64,
    /// Everything in `minimal`, transactions and their senders.
    pub full: f64,
    /// All components.
    pub archive: f64,
}

impl V2Snapshot {
    /// Selects the newest snapshot of `network` and its timestamp.
    pub fn latest<'a>(snapshots: &'a [Self], network: &str) -> anyhow::Result<(u64, &'a Self)> {
        snapshots
            .iter()
            .filter(|snapshot| snapshot.network == network)
            .map(|snapshot| {
                let timestamp = snapshot.timestamp.parse::<u64>().with_context(|| {
                    format!("invalid timestamp {:?} for network {network}", snapshot.timestamp)
                })?;
                Ok((timestamp, snapshot))
            })
            .collect::<anyhow::Result<Vec<_>>>()?
            .into_iter()
            .max_by_key(|(timestamp, _)| *timestamp)
            .with_context(|| format!("no v2 snapshot found for network {network}"))
    }

    /// Size of the component called `name`.
    pub fn component_size(&self, name: &str) -> anyhow::Result<f64> {
        self.components
            .iter()
            .find(|component| component.name == name)
            .map(|component| component.size as f64)
            .with_context(|| format!("snapshot is missing component {name}"))
    }

    /// Sums the components that each profile downloads.
    pub fn profile_sizes(&self) -> anyhow::Result<ProfileSizes> {
        let minimal = self.component_size("state")? + self.component_size("headers")?;
        let full = minimal
            + self.component_size("transactions")?
            + self.component_size("transaction_senders")?;
        let archive = self.components.iter().map(|component| component.size as f64).sum();
        Ok(ProfileSizes { minimal, full, archive })
    }
}

/// Reports the age and size of the latest snapshots published in buckets and by the v2 API.
#[derive(Debug)]
pub struct SnapshotsCollector {
    client: Client,
    buckets: Vec<String>,
    v2: Option<(Url, String)>,
    metrics: Metrics,
}

impl SnapshotsCollector {
    /// Time between checks.
    pub const POLL_INTERVAL: Duration = Duration::from_secs(60 * 60);
    /// Longest a request takes, including the response body.
    pub const REQUEST_TIMEOUT: Duration = Duration::from_secs(30);
    /// Digits of the Unix timestamp at the end of a snapshot file name.
    pub const TIMESTAMP_DIGITS: usize = 10;

    /// Creates a collector, or `None` when no snapshots are configured. The v2 API needs both a URL
    /// and a network.
    pub fn from_args(args: &RpcCollectorArgs, metrics: Metrics) -> anyhow::Result<Option<Self>> {
        let buckets = args.snapshots_s3_buckets.0.clone();
        let v2 = args
            .snapshots_v2_api_url
            .0
            .as_ref()
            .map(|url| url.url().clone())
            .zip(args.snapshots_v2_network.0.clone());
        if buckets.is_empty() && v2.is_none() {
            return Ok(None);
        }
        let client = Client::builder()
            .timeout(Self::REQUEST_TIMEOUT)
            // Web application firewalls commonly reject requests without a user agent.
            .user_agent(env!("CARGO_PKG_NAME"))
            .build()
            .context("failed to create HTTP client")?;
        Ok(Some(Self { client, buckets, v2, metrics }))
    }

    /// Polls until cancelled.
    pub async fn run(self, cancel: CancellationToken) -> anyhow::Result<()> {
        let mut ticker = tokio::time::interval(Self::POLL_INTERVAL);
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

    /// Checks all sources concurrently.
    pub async fn poll(&self) {
        let buckets = join_all(self.buckets.iter().map(async |bucket| {
            if let Err(error) = self.check_bucket(bucket).await {
                self.metrics.count(MetricNames::SNAPSHOT_ERROR, 1, &[("bucket", bucket)]);
                error!(bucket = %bucket, error = %format!("{error:#}"), "failed to check snapshot bucket");
            }
        }));
        let v2 = async {
            let Some((url, network)) = &self.v2 else { return };
            if let Err(error) = self.check_v2(url, network).await {
                let tags = [("version", "v2"), ("network", network.as_str())];
                self.metrics.count(MetricNames::SNAPSHOT_ERROR, 1, &tags);
                error!(network = %network, error = %format!("{error:#}"), "failed to check v2 snapshots");
            }
        };
        join(buckets, v2).await;
    }

    /// Reports the snapshot that the `latest` file of a bucket names.
    pub async fn check_bucket(&self, bucket: &str) -> anyhow::Result<()> {
        let latest = Self::ensure_ok(self.client.get(format!("{bucket}/latest")).send().await)?;
        let file = latest.text().await.map_err(HttpTransport::redact)?;
        let timestamp = Self::file_timestamp(&file)
            .with_context(|| format!("invalid snapshot file name {file:?}"))?;
        let head = Self::ensure_ok(self.client.head(format!("{bucket}/{file}")).send().await)?;
        // `Response::content_length` is the length of the received body, which is empty here.
        let size: u64 = head
            .headers()
            .get(CONTENT_LENGTH)
            .context("snapshot has no content length")?
            .to_str()?
            .parse()?;

        let tags = [("bucket", bucket)];
        self.report_time(timestamp, &tags);
        self.metrics.gauge(MetricNames::SNAPSHOT_SIZE, size as f64, &tags);
        debug!(bucket = %bucket, file = %file, size, "checked snapshot bucket");
        Ok(())
    }

    /// Reports the newest snapshot of `network` that the v2 API lists.
    pub async fn check_v2(&self, url: &Url, network: &str) -> anyhow::Result<()> {
        let response = Self::ensure_ok(self.client.get(url.clone()).send().await)?;
        let body = response.bytes().await.map_err(HttpTransport::redact)?;
        let snapshots: Vec<V2Snapshot> =
            serde_json::from_slice(&body).context("failed to decode snapshots")?;
        let (timestamp, snapshot) = V2Snapshot::latest(&snapshots, network)?;
        let sizes = snapshot.profile_sizes()?;

        self.report_time(timestamp, &[("version", "v2"), ("network", network)]);
        for (profile, size) in
            [("minimal", sizes.minimal), ("full", sizes.full), ("archive", sizes.archive)]
        {
            self.metrics.gauge(
                MetricNames::SNAPSHOT_SIZE,
                size,
                &[("version", "v2"), ("network", network), ("profile", profile)],
            );
        }
        debug!(network = %network, timestamp, "checked v2 snapshots");
        Ok(())
    }

    /// Reports the creation time and age of a snapshot.
    pub fn report_time(&self, timestamp: u64, tags: &[(&str, &str)]) {
        self.metrics.gauge(MetricNames::SNAPSHOT_SUCCESS, timestamp as f64, tags);
        self.metrics.gauge(MetricNames::SNAPSHOT_AGE, UnixTime::age_seconds(timestamp), tags);
    }

    /// Unwraps a response with status 200. Errors do not contain the URL.
    pub fn ensure_ok(result: reqwest::Result<Response>) -> anyhow::Result<Response> {
        let response = result.map_err(HttpTransport::redact)?;
        ensure!(response.status() == StatusCode::OK, "unexpected status {}", response.status());
        Ok(response)
    }

    /// Reads the timestamp from a file name ending in `<timestamp>.tar.gz` or `<timestamp>.tar.zst`.
    pub fn file_timestamp(file: &str) -> Option<u64> {
        let stem = file.strip_suffix(".tar.gz").or_else(|| file.strip_suffix(".tar.zst"))?;
        let digits = stem.get(stem.len().checked_sub(Self::TIMESTAMP_DIGITS)?..)?;
        digits.bytes().all(|byte| byte.is_ascii_digit()).then(|| digits.parse().ok())?
    }
}

#[cfg(test)]
mod tests {
    use axum::{Router, routing::get};
    use rstest::rstest;

    use super::*;
    use crate::test_utils::{MetricsCapture, TestArgs, TestServer};

    const V2_SNAPSHOTS: &str = r#"[
        {"network": "mainnet", "timestamp": "1783909607"},
        {"network": "sepolia", "timestamp": "1783816450"},
        {
            "network": "sepolia",
            "timestamp": "1783902850",
            "size": 220,
            "components": [
                {"name": "state", "displayName": "State (mdbx)", "size": 100},
                {"name": "headers", "displayName": "Headers", "size": 30},
                {"name": "transactions", "displayName": "Transactions", "size": 70},
                {"name": "transaction_senders", "displayName": "Senders", "size": 5},
                {"name": "receipts", "displayName": "Receipts", "size": 7},
                {"name": "rocksdb_indices", "displayName": "Indices", "size": 8}
            ]
        }
    ]"#;

    /// Polls once with `args` and returns the emitted lines without the age, which varies.
    async fn poll(args: &[&str]) -> Vec<String> {
        let capture = MetricsCapture::new();
        SnapshotsCollector::from_args(&TestArgs::parse(args), capture.metrics.clone())
            .unwrap()
            .unwrap()
            .poll()
            .await;
        let (ages, lines): (Vec<_>, Vec<_>) =
            capture.lines().into_iter().partition(|line| line.starts_with("base.snapshot.age:"));
        let times = lines.iter().filter(|line| line.starts_with("base.snapshot.time:")).count();
        assert_eq!(ages.len(), times);
        lines
    }

    #[tokio::test]
    async fn reports_the_latest_snapshot_of_a_bucket() {
        let app = Router::new()
            .route("/data/latest", get(async || "base-1700000000.tar.zst"))
            .route("/data/base-1700000000.tar.zst", get(async || "snapshot"));
        let bucket = format!("{}/data", TestServer::serve(app).await);
        assert_eq!(
            poll(&[&format!("--snapshots-s3-bucket={bucket}")]).await,
            [
                format!("base.snapshot.time:1700000000|g|#bucket:{bucket}"),
                format!("base.snapshot.size:8|g|#bucket:{bucket}"),
            ]
        );
    }

    #[rstest]
    #[case::missing_latest("/other", "base-1700000000.tar.gz")]
    #[case::missing_snapshot("/latest", "base-1700000000.tar.gz")]
    #[case::invalid_name("/latest", "base.tar.gz")]
    #[tokio::test]
    async fn counts_bucket_errors(#[case] path: &str, #[case] body: &'static str) {
        let bucket = TestServer::serve(Router::new().route(path, get(async move || body))).await;
        assert_eq!(
            poll(&[&format!("--snapshots-s3-bucket={bucket}")]).await,
            [format!("base.snapshot.error:1|c|#bucket:{bucket}")]
        );
    }

    #[tokio::test]
    async fn an_unreachable_bucket_does_not_affect_others() {
        let app = Router::new()
            .route("/latest", get(async || "1700000000.tar.gz"))
            .route("/1700000000.tar.gz", get(async || "snapshot"));
        let bucket = TestServer::serve(app).await;
        let unreachable = "http://127.0.0.1:1";
        let lines = poll(&[&format!("--snapshots-s3-bucket={unreachable},{bucket}")]).await;
        assert!(lines.contains(&format!("base.snapshot.error:1|c|#bucket:{unreachable}")));
        assert!(lines.contains(&format!("base.snapshot.size:8|g|#bucket:{bucket}")));
    }

    #[tokio::test]
    async fn reports_v2_profiles_of_the_newest_snapshot() {
        let url = TestServer::serve(Router::new().route("/", get(async || V2_SNAPSHOTS))).await;
        let url = format!("--snapshots-v2-api-url={url}");
        assert_eq!(
            poll(&[&url, "--snapshots-v2-network=sepolia"]).await,
            [
                "base.snapshot.time:1783902850|g|#version:v2,network:sepolia",
                "base.snapshot.size:130|g|#version:v2,network:sepolia,profile:minimal",
                "base.snapshot.size:205|g|#version:v2,network:sepolia,profile:full",
                "base.snapshot.size:220|g|#version:v2,network:sepolia,profile:archive",
            ]
        );
    }

    #[rstest]
    #[case::unknown_network("zeronet", V2_SNAPSHOTS)]
    #[case::missing_components("mainnet", V2_SNAPSHOTS)]
    #[case::invalid_timestamp("mainnet", r#"[{"network": "mainnet", "timestamp": "today"}]"#)]
    #[case::invalid_json("mainnet", "<html>")]
    #[tokio::test]
    async fn counts_v2_errors(#[case] network: &str, #[case] body: &'static str) {
        let url = TestServer::serve(Router::new().route("/", get(async move || body))).await;
        let url = format!("--snapshots-v2-api-url={url}");
        assert_eq!(
            poll(&[&url, &format!("--snapshots-v2-network={network}")]).await,
            [format!("base.snapshot.error:1|c|#version:v2,network:{network}")]
        );
    }

    #[rstest]
    #[case::nothing(&[], false)]
    #[case::v2_without_network(&["--snapshots-v2-api-url=http://localhost:1"], false)]
    #[case::v2_without_url(&["--snapshots-v2-network=sepolia"], false)]
    #[case::bucket(&["--snapshots-s3-bucket=http://localhost:1"], true)]
    fn runs_only_when_configured(#[case] args: &[&str], #[case] expected: bool) {
        let metrics = MetricsCapture::new().metrics;
        let collector = SnapshotsCollector::from_args(&TestArgs::parse(args), metrics).unwrap();
        assert_eq!(collector.is_some(), expected);
    }

    #[rstest]
    #[case("base-mainnet-archive-1700000000.tar.gz", Some(1_700_000_000))]
    #[case("1700000000.tar.zst", Some(1_700_000_000))]
    #[case("1700000000.tar.gz\n", None)]
    #[case("170000000.tar.gz", None)]
    #[case("base-+700000000.tar.gz", None)]
    #[case("1700000000.zip", None)]
    fn parses_file_timestamps(#[case] file: &str, #[case] expected: Option<u64>) {
        assert_eq!(SnapshotsCollector::file_timestamp(file), expected);
    }
}
