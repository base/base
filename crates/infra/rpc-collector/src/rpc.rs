use std::{
    fmt,
    str::FromStr,
    task::{Context, Poll},
    time::Duration,
};

use alloy_eips::BlockNumberOrTag;
use alloy_json_rpc::{RequestPacket, ResponsePacket, RpcError};
use alloy_network::{BlockResponse, Network, primitives::HeaderResponse};
use alloy_provider::{Provider, RootProvider};
use alloy_rpc_client::ClientBuilder;
use alloy_transport::{TransportError, TransportErrorKind, TransportFut, utils::guess_local_url};
use anyhow::{Context as _, ensure};
use backon::{ExponentialBuilder, Retryable};
use tower::Service;
use tracing::debug;
use url::Url;

use crate::{ErrorChain, UnixTime};

/// An HTTP(S) endpoint. Its `Debug` output shows the host only, because the path, query and user
/// info can carry credentials.
#[derive(Clone, PartialEq, Eq)]
pub struct RpcUrl {
    raw: String,
    url: Url,
}

impl RpcUrl {
    /// The URL exactly as configured. It may carry credentials, so do not log it.
    pub fn as_str(&self) -> &str {
        &self.raw
    }

    /// The parsed URL. It may carry credentials, so do not log it.
    pub const fn url(&self) -> &Url {
        &self.url
    }

    /// Host and port exactly as configured, free of credentials.
    pub fn host(&self) -> &str {
        let (_, rest) = self.raw.split_once("://").unwrap_or_default();
        let authority = rest.split(['/', '\\', '?', '#']).next().unwrap_or_default();
        authority.rsplit_once('@').map_or(authority, |(_, host)| host)
    }

    /// Scheme, host and port exactly as configured, free of credentials.
    pub fn origin(&self) -> String {
        let (scheme, _) = self.raw.split_once("://").unwrap_or_default();
        format!("{scheme}://{}", self.host())
    }
}

impl fmt::Debug for RpcUrl {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_tuple("RpcUrl").field(&self.host()).finish()
    }
}

impl FromStr for RpcUrl {
    type Err = anyhow::Error;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        let raw = value.trim().to_string();
        let url = Url::parse(&raw).context("invalid URL")?;
        ensure!(matches!(url.scheme(), "http" | "https"), "URL must use http or https");
        ensure!(raw.contains("://"), "URL must contain ://");
        Ok(Self { raw, url })
    }
}

/// JSON-RPC over HTTP. Unlike alloy's transport it reports every non-success status as an HTTP
/// error, even when the body is a JSON-RPC error, so rate limiting stays visible. Its errors never
/// contain the endpoint URL or response bodies.
#[derive(Clone)]
pub struct HttpTransport {
    client: reqwest::Client,
    url: Url,
}

impl fmt::Debug for HttpTransport {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("HttpTransport").finish_non_exhaustive()
    }
}

impl HttpTransport {
    /// How long idle connections are kept, short enough to drop them before load balancers do so
    /// silently.
    pub const POOL_IDLE_TIMEOUT: Duration = Duration::from_secs(60);

    /// Sent with every request, because web application firewalls commonly reject requests
    /// without a user agent.
    pub const USER_AGENT: &str = env!("CARGO_PKG_NAME");
    /// Stands in for response bodies in errors.
    pub const OMITTED: &str = "[omitted]";

    /// Creates a transport whose requests, including the response body, take at most `timeout`.
    pub fn new(url: &RpcUrl, timeout: Duration) -> anyhow::Result<Self> {
        Ok(Self { client: Self::client(timeout)?, url: url.url().clone() })
    }

    /// Creates the HTTP client used for all outgoing requests.
    pub fn client(timeout: Duration) -> anyhow::Result<reqwest::Client> {
        reqwest::Client::builder()
            .timeout(timeout)
            .pool_idle_timeout(Self::POOL_IDLE_TIMEOUT)
            .user_agent(Self::USER_AGENT)
            .build()
            .context("failed to create HTTP client")
    }

    /// Sends one request packet.
    pub async fn send(self, request: RequestPacket) -> Result<ResponsePacket, TransportError> {
        let response = self
            .client
            .post(self.url)
            .headers(request.headers())
            .json(&request)
            .send()
            .await
            .map_err(Self::redact)?;
        let status = response.status();
        if !status.is_success() {
            return Err(TransportErrorKind::http_error(status.as_u16(), Self::OMITTED.to_string()));
        }
        let body = response.bytes().await.map_err(Self::redact)?;
        serde_json::from_slice(&body)
            .map_err(|err| TransportError::DeserError { err, text: Self::OMITTED.to_string() })
    }

    /// Flattens an error and its causes into one message without the URL.
    pub fn redact(error: reqwest::Error) -> TransportError {
        TransportErrorKind::custom_str(&ErrorChain(&error.without_url()).to_string())
    }
}

impl Service<RequestPacket> for HttpTransport {
    type Response = ResponsePacket;
    type Error = TransportError;
    type Future = TransportFut<'static>;

    fn poll_ready(&mut self, _cx: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
        Poll::Ready(Ok(()))
    }

    fn call(&mut self, request: RequestPacket) -> Self::Future {
        Box::pin(self.clone().send(request))
    }
}

/// Provider construction and shared RPC helpers.
#[derive(Debug, Clone, Copy)]
pub struct Rpc;

impl Rpc {
    /// Request timeout of the providers that recorders use.
    pub const REQUEST_TIMEOUT: Duration = Duration::from_secs(15);
    /// Request timeout for node health checks and canary builders.
    pub const PROBE_TIMEOUT: Duration = Duration::from_secs(5);
    /// Most retries of one request.
    pub const MAX_RETRIES: usize = 3;
    /// Delay before the first retry. It doubles for each further one.
    pub const RETRY_DELAY: Duration = Duration::from_millis(200);
    /// Block age from which requests are not retried, so that retries cannot keep a collector
    /// behind the chain. It leaves room to retry a request that timed out.
    pub const MAX_RETRY_BLOCK_AGE: Duration = Duration::from_secs(30);
    /// JSON-RPC errors that repeating the request cannot fix: invalid request, method not found
    /// and invalid params.
    pub const PERMANENT_ERROR_CODES: [i64; 3] = [-32600, -32601, -32602];

    /// Creates a provider without contacting the endpoint.
    pub fn connect<N: Network>(url: &RpcUrl, timeout: Duration) -> anyhow::Result<RootProvider<N>> {
        let transport = HttpTransport::new(url, timeout)?;
        Ok(RootProvider::new(
            ClientBuilder::default().transport(transport, guess_local_url(url.url())),
        ))
    }

    /// Whether the endpoint answered with HTTP status 429.
    pub fn is_rate_limited(error: &TransportError) -> bool {
        matches!(
            error,
            RpcError::Transport(kind)
                if kind.as_http_error().is_some_and(|http| http.is_rate_limit_err())
        )
    }

    /// Whether repeating the request can succeed: the endpoint could not be reached, was
    /// overloaded, or does not know the block yet.
    pub fn is_transient(error: &TransportError) -> bool {
        match error {
            RpcError::Transport(kind) => kind
                .as_http_error()
                .is_none_or(|http| http.is_rate_limit_err() || http.status >= 500),
            RpcError::ErrorResp(response) => !Self::PERMANENT_ERROR_CODES.contains(&response.code),
            RpcError::NullResp => true,
            _ => false,
        }
    }

    /// Runs a request of `recorder` about the block with `header`, retrying transient failures
    /// while the block is recent.
    pub async fn retry<H, T, F>(
        recorder: &'static str,
        header: &H,
        request: impl FnMut() -> F,
    ) -> Result<T, TransportError>
    where
        H: HeaderResponse,
        F: Future<Output = Result<T, TransportError>>,
    {
        let backoff = ExponentialBuilder::default()
            .with_min_delay(Self::RETRY_DELAY)
            .with_max_times(Self::MAX_RETRIES);
        request
            .retry(backoff)
            .when(Self::is_transient)
            .adjust(|_, delay| {
                let age = UnixTime::age_seconds(header.timestamp());
                delay.filter(|delay| {
                    age + delay.as_secs_f64() < Self::MAX_RETRY_BLOCK_AGE.as_secs_f64()
                })
            })
            .notify(|error, delay| {
                debug!(
                    recorder,
                    block = header.number(),
                    delay = ?delay,
                    error = %ErrorChain(error),
                    "retrying request"
                );
            })
            .await
    }

    /// Fetches the header of a block.
    pub async fn header<N: Network>(
        provider: &RootProvider<N>,
        block: BlockNumberOrTag,
    ) -> Result<N::HeaderResponse, TransportError> {
        let block = provider.get_block_by_number(block).await?;
        block.map(|block| block.header().clone()).ok_or(RpcError::NullResp)
    }

    /// Fetches a block with full transactions, or `None` when it does not exist yet.
    pub async fn block_by_number<N: Network>(
        provider: &RootProvider<N>,
        number: u64,
    ) -> Result<Option<N::BlockResponse>, TransportError> {
        provider.get_block_by_number(number.into()).full().await
    }
}

#[cfg(test)]
mod tests {
    use alloy_network::Ethereum;
    use alloy_primitives::Address;
    use axum::{
        Router,
        http::{HeaderMap, StatusCode, header::USER_AGENT},
        routing::post,
    };
    use rstest::rstest;
    use tokio::net::TcpListener;

    use super::*;
    use crate::{IGasPriceOracle, test_utils::TestServer};

    /// Serves one fixed response and returns a credential-bearing URL for it.
    async fn serve(status: StatusCode, body: &'static str) -> RpcUrl {
        let app = Router::new().route("/secret-key", post(async move || (status, body)));
        format!("{}/secret-key", TestServer::serve(app).await).parse().unwrap()
    }

    async fn block_number_error(url: &RpcUrl, timeout: Duration) -> TransportError {
        Rpc::connect::<Ethereum>(url, timeout).unwrap().get_block_number().await.unwrap_err()
    }

    #[rstest]
    #[case("https://node.example.com/secret-key", "node.example.com", "https://node.example.com")]
    #[case(
        "https://node.example.com:443?key=secret-key",
        "node.example.com:443",
        "https://node.example.com:443"
    )]
    #[case(
        "https://user:secret-key@node.example.com:8545/?key=1",
        "node.example.com:8545",
        "https://node.example.com:8545"
    )]
    fn url_exposes_host_and_origin_without_credentials(
        #[case] value: &str,
        #[case] host: &str,
        #[case] origin: &str,
    ) {
        let url: RpcUrl = value.parse().unwrap();
        assert_eq!(url.host(), host);
        assert_eq!(url.origin(), origin);
        assert_eq!(url.as_str(), value);
        assert!(!format!("{url:?}").contains("secret-key"));
    }

    #[rstest]
    #[case("")]
    #[case("node.example.com:8545")]
    #[case("wss://node.example.com")]
    fn rejects_unsupported_urls(#[case] value: &str) {
        value.parse::<RpcUrl>().unwrap_err();
    }

    #[tokio::test]
    async fn returns_results() {
        let url = serve(StatusCode::OK, r#"{"jsonrpc":"2.0","id":0,"result":"0x10"}"#).await;
        let provider = Rpc::connect::<Ethereum>(&url, Rpc::PROBE_TIMEOUT).unwrap();
        assert_eq!(provider.get_block_number().await.unwrap(), 16);
    }

    #[tokio::test]
    async fn sends_a_user_agent() {
        let app = Router::new().fallback(async |headers: HeaderMap| {
            assert_eq!(headers[USER_AGENT], "base-rpc-collector");
            r#"{"jsonrpc":"2.0","id":0,"result":"0x10"}"#
        });
        let url = TestServer::serve(app).await.parse().unwrap();
        let provider = Rpc::connect::<Ethereum>(&url, Rpc::PROBE_TIMEOUT).unwrap();
        provider.get_block_number().await.unwrap();
    }

    #[tokio::test]
    async fn logged_decode_errors_omit_the_response() {
        let body = r#"{"jsonrpc":"2.0","id":0,"result":{"secret-key":1}}"#;
        let url = serve(StatusCode::OK, body).await;
        let provider = Rpc::connect::<Ethereum>(&url, Rpc::PROBE_TIMEOUT).unwrap();
        let contract = IGasPriceOracle::new(Address::ZERO, &provider);
        let provider_error = || async { provider.get_block_number().await.unwrap_err() };
        let contract_error = || async { contract.l1BaseFee().call().await.unwrap_err() };

        for error in [
            anyhow::Error::new(provider_error().await),
            anyhow::Error::new(provider_error().await).context("inner").context("outer"),
            anyhow::Error::new(contract_error().await),
            anyhow::Error::new(contract_error().await).context("inner").context("outer"),
        ] {
            let logged = ErrorChain(error.as_ref()).to_string();
            assert!(logged.contains("deserialization error: invalid type: map"), "{logged}");
            assert!(!logged.contains("secret-key"), "{logged}");
        }
    }

    #[rstest]
    #[case(StatusCode::TOO_MANY_REQUESTS, "slow down", true)]
    #[case(
        StatusCode::TOO_MANY_REQUESTS,
        r#"{"jsonrpc":"2.0","id":0,"error":{"code":-32005,"message":"slow down"}}"#,
        true
    )]
    #[case(StatusCode::INTERNAL_SERVER_ERROR, "429 Too Many Requests", false)]
    #[case(
        StatusCode::OK,
        r#"{"jsonrpc":"2.0","id":0,"error":{"code":-32000,"message":"429 Too Many Requests"}}"#,
        false
    )]
    #[case(StatusCode::OK, "secret-key", false)]
    #[tokio::test]
    async fn classifies_rate_limiting_by_status(
        #[case] status: StatusCode,
        #[case] body: &'static str,
        #[case] expected: bool,
    ) {
        let error = block_number_error(&serve(status, body).await, Rpc::PROBE_TIMEOUT).await;
        assert_eq!(Rpc::is_rate_limited(&error), expected);
        assert!(!format!("{error} {error:?}").contains("secret-key"));
    }

    #[rstest]
    #[case(429, true)]
    #[case(500, true)]
    #[case(502, true)]
    #[case(400, false)]
    #[case(404, false)]
    fn only_overload_and_server_statuses_are_transient(
        #[case] status: u16,
        #[case] expected: bool,
    ) {
        let error = TransportErrorKind::http_error(status, String::new());
        assert_eq!(Rpc::is_transient(&error), expected);
    }

    #[tokio::test]
    async fn connection_errors_name_the_cause_but_not_the_url() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        drop(listener);
        let url = format!("http://{address}/secret-key").parse().unwrap();
        let error = block_number_error(&url, Rpc::PROBE_TIMEOUT).await;
        assert!(Rpc::is_transient(&error));
        let error = format!("{error:?}");
        assert!(error.contains("refused"), "{error}");
        assert!(!error.contains("secret-key"), "{error}");
    }

    #[tokio::test]
    async fn unresponsive_endpoints_time_out() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}/secret-key", listener.local_addr().unwrap()).parse().unwrap();
        let error = block_number_error(&url, Duration::from_millis(50)).await;
        assert!(Rpc::is_transient(&error));
        assert!(error.to_string().contains("timed out"), "{error}");
    }
}
