//! Shared helpers for unit tests: captured metrics, mocked providers and parsed arguments.

use std::{
    io,
    sync::{Arc, Mutex},
};

use alloy_network::Network;
use alloy_provider::RootProvider;
use alloy_rpc_client::RpcClient;
use alloy_transport::mock::Asserter;
use cadence::MetricSink;

use crate::{DefaultTags, Metrics, RpcCollectorArgs};

/// Records emitted `StatsD` lines instead of sending them.
#[derive(Debug)]
pub struct MetricsCapture {
    /// Emitter to hand to the code under test.
    pub metrics: Metrics,
    lines: Arc<Mutex<Vec<String>>>,
}

impl MetricsCapture {
    /// Creates an empty capture without default tags.
    pub fn new() -> Self {
        let lines = Arc::new(Mutex::new(Vec::new()));
        let sink = CaptureSink(Arc::clone(&lines));
        Self { metrics: Metrics::with_sink(sink, &DefaultTags::default()), lines }
    }

    /// Drains the lines emitted since the last call, in emission order.
    pub fn lines(&self) -> Vec<String> {
        std::mem::take(&mut *self.lines.lock().unwrap())
    }
}

impl Default for MetricsCapture {
    fn default() -> Self {
        Self::new()
    }
}

/// Sink behind [`MetricsCapture`].
#[derive(Debug)]
pub struct CaptureSink(Arc<Mutex<Vec<String>>>);

impl MetricSink for CaptureSink {
    fn emit(&self, line: &str) -> io::Result<usize> {
        self.0.lock().unwrap().push(line.to_string());
        Ok(line.len())
    }
}

/// Providers answering from a queue of canned responses.
#[derive(Debug)]
pub struct MockRpc;

impl MockRpc {
    /// Creates a provider served by `asserter`, which also records the requests.
    pub fn provider<N: Network>(asserter: &Asserter) -> RootProvider<N> {
        RootProvider::new(RpcClient::mocked(asserter.clone()))
    }
}

/// Collector arguments with every required value set.
#[derive(Debug)]
pub struct TestArgs;

impl TestArgs {
    /// Required arguments, all pointing at localhost or placeholder accounts.
    pub const REQUIRED: [&str; 16] = [
        "--l1-rpc-url=http://localhost:1",
        "--l2-rpc-url=http://localhost:2",
        "--poll-l1-ms=1000",
        "--poll-l2-ms=1000",
        "--poll-health-check-ms=1000",
        "--optimism-portal-address=0xa000000000000000000000000000000000000001",
        "--l1-standard-bridge-address=0xa000000000000000000000000000000000000002",
        "--ethereum-proposer-address=0xa000000000000000000000000000000000000003",
        "--ethereum-batcher-address=0xa000000000000000000000000000000000000004",
        "--ethereum-batch-inbox-address=0xa000000000000000000000000000000000000005",
        "--l1-system-config-address=0xa000000000000000000000000000000000000006",
        "--l1-nodes=http://localhost:3",
        "--l2-nodes=http://localhost:4",
        "--l2-sequencer=http://localhost:5",
        "--l1-nodes-grace-period-ms=60000",
        "--l2-nodes-grace-period-ms=60000",
    ];

    /// Parses the required arguments with `overrides` replacing or extending them.
    pub fn try_parse(overrides: &[&str]) -> Result<RpcCollectorArgs, clap::Error> {
        let flag = |arg: &str| arg.split('=').next().map(str::to_string);
        let required = Self::REQUIRED
            .into_iter()
            .filter(|arg| !overrides.iter().any(|other| flag(other) == flag(arg)));
        RpcCollectorArgs::try_parse_redacted(
            std::iter::once("rpc-collector").chain(required).chain(overrides.iter().copied()),
        )
    }

    /// Like [`Self::try_parse`], panicking on invalid arguments.
    pub fn parse(overrides: &[&str]) -> RpcCollectorArgs {
        Self::try_parse(overrides).unwrap()
    }
}
