//! Shared helpers for unit tests: captured metrics, mocked providers and parsed arguments.

use std::{
    io,
    sync::{Arc, Mutex},
};

use alloy_consensus::{
    Header, SignableTransaction, Signed, TxEip1559, TxLegacy, transaction::Recovered,
};
use alloy_network::Network;
use alloy_primitives::{Address, Bytes, Signature};
use alloy_provider::RootProvider;
use alloy_rpc_client::RpcClient;
use alloy_rpc_types_eth::{Block, BlockTransactions};
use alloy_transport::mock::Asserter;
use axum::{Router, http::StatusCode};
use base_common_consensus::{BaseTransactionInfo, BaseTxEnvelope, TxDeposit};
use base_common_network::Base;
use cadence::MetricSink;
use tokio::net::TcpListener;

use crate::{DefaultTags, Metrics, Rpc, RpcCollectorArgs};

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

    /// Creates a provider whose endpoint answers every request with `status`.
    pub async fn failing<N: Network>(status: u16) -> RootProvider<N> {
        let status = StatusCode::from_u16(status).unwrap();
        let url = TestServer::serve(Router::new().fallback(async move || status)).await;
        Rpc::connect(&url.parse().unwrap(), Rpc::PROBE_TIMEOUT).unwrap()
    }

    /// Takes the oldest request, which must be an `eth_call`, and returns its target and block.
    pub fn pop_call(asserter: &Asserter) -> (Address, String) {
        let request = asserter.pop_request().unwrap();
        assert_eq!(request.method(), "eth_call");
        let params: serde_json::Value =
            serde_json::from_str(request.params().unwrap().get()).unwrap();
        let field = |value: &serde_json::Value| value.as_str().unwrap().to_string();
        (field(&params[0]["to"]).parse().unwrap(), field(&params[1]))
    }
}

/// HTTP servers on localhost.
#[derive(Debug)]
pub struct TestServer;

impl TestServer {
    /// Serves `app` until the test ends and returns its base URL.
    pub async fn serve(app: Router) -> String {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        format!("http://{address}")
    }
}

/// L2 blocks as returned by an RPC node.
#[derive(Debug)]
pub struct TestBlock;

impl TestBlock {
    /// Base fee of the blocks in wei.
    pub const BASE_FEE: u64 = 1_000_000_000;

    /// Creates a block without transactions.
    pub fn empty(number: u64, timestamp: u64) -> <Base as Network>::BlockResponse {
        Self::with_tips(number, timestamp, &[])
    }

    /// Creates a block with one transaction per priority fee, or a deposit for `None`.
    pub fn with_tips(
        number: u64,
        timestamp: u64,
        tips: &[Option<u128>],
    ) -> <Base as Network>::BlockResponse {
        let transaction = |tip: &Option<u128>| {
            let envelope: BaseTxEnvelope = tip.map_or_else(
                || TxDeposit::default().into(),
                |tip| {
                    let transaction = TxEip1559 {
                        max_priority_fee_per_gas: tip,
                        max_fee_per_gas: tip + u128::from(Self::BASE_FEE),
                        ..Default::default()
                    };
                    transaction.into_signed(Signature::test_signature()).into()
                },
            );
            <Base as Network>::TransactionResponse::from_transaction(
                Recovered::new_unchecked(envelope, Address::ZERO),
                BaseTransactionInfo::default(),
            )
        };
        let header = Header {
            number,
            timestamp,
            base_fee_per_gas: Some(Self::BASE_FEE),
            ..Default::default()
        };
        Block::empty(alloy_rpc_types_eth::Header::new(header).into())
            .with_transactions(BlockTransactions::Full(tips.iter().map(transaction).collect()))
    }
}

/// L2 blocks and transactions.
#[derive(Debug)]
pub struct L2Fixtures;

impl L2Fixtures {
    /// Creates a block with full transactions.
    pub fn block(
        base_fee: u64,
        transactions: Vec<BaseTxEnvelope>,
    ) -> <Base as Network>::BlockResponse {
        let transactions = transactions.into_iter().map(|transaction| {
            <Base as Network>::TransactionResponse::from_transaction(
                Recovered::new_unchecked(transaction, Address::ZERO),
                BaseTransactionInfo::default(),
            )
        });
        let mut header = <Base as Network>::HeaderResponse::default();
        header.inner.inner.base_fee_per_gas = Some(base_fee);
        <Base as Network>::BlockResponse::new(header, transactions.collect::<Vec<_>>().into())
    }

    /// Creates a legacy transaction.
    pub fn legacy(gas_price: u128) -> BaseTxEnvelope {
        Self::signed(TxLegacy { gas_price, ..Default::default() })
    }

    /// Wraps a transaction with a placeholder signature.
    pub fn signed<T>(transaction: T) -> BaseTxEnvelope
    where
        T: SignableTransaction<Signature>,
        BaseTxEnvelope: From<Signed<T>>,
    {
        transaction.into_signed(Signature::test_signature()).into()
    }

    /// Creates a deposit transaction.
    pub fn deposit(to: Address, input: Bytes) -> BaseTxEnvelope {
        TxDeposit { to: to.into(), input, ..Default::default() }.into()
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
