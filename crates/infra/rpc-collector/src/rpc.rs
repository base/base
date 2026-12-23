use std::{
    error::Error,
    fmt,
    str::FromStr,
    task::{Context, Poll},
    time::Duration,
};

use alloy_eips::BlockNumberOrTag;
use alloy_json_rpc::{RequestPacket, ResponsePacket, RpcError};
use alloy_network::{BlockResponse, Network};
use alloy_provider::{Provider, RootProvider};
use alloy_rpc_client::ClientBuilder;
use alloy_transport::{TransportError, TransportErrorKind, TransportFut, utils::guess_local_url};
use anyhow::{Context as _, ensure};
use tower::Service;
use url::Url;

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

    /// Creates a transport whose requests, including the response body, take at most `timeout`.
    pub fn new(url: &RpcUrl, timeout: Duration) -> anyhow::Result<Self> {
        let client = reqwest::Client::builder()
            .timeout(timeout)
            .pool_idle_timeout(Self::POOL_IDLE_TIMEOUT)
            .build()
            .context("failed to create HTTP client")?;
        Ok(Self { client, url: url.url().clone() })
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
            return Err(TransportErrorKind::http_error(status.as_u16(), "[omitted]".to_string()));
        }
        let body = response.bytes().await.map_err(Self::redact)?;
        serde_json::from_slice(&body)
            .map_err(|err| TransportError::DeserError { err, text: "[omitted]".to_string() })
    }

    /// Flattens an error and its causes into one message without the URL.
    pub fn redact(error: reqwest::Error) -> TransportError {
        let error = error.without_url();
        let mut message = error.to_string();
        let mut source = error.source();
        while let Some(cause) = source {
            message.push_str(&format!(": {cause}"));
            source = cause.source();
        }
        TransportErrorKind::custom_str(&message)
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

    /// Fetches the header of the latest block.
    pub async fn latest_header<N: Network>(
        provider: &RootProvider<N>,
    ) -> Result<N::HeaderResponse, TransportError> {
        let block =
            provider.get_block_by_number(BlockNumberOrTag::Latest).await.map_err(|error| {
                match error {
                    // The default message repeats the whole block.
                    RpcError::DeserError { err, .. } => {
                        RpcError::DeserError { err, text: "[omitted]".to_string() }
                    }
                    error => error,
                }
            })?;
        block.map(|block| block.header().clone()).ok_or(RpcError::NullResp)
    }

    /// Fetches a block with full transactions, or `None` when it does not exist yet.
    pub async fn block_by_number<N: Network>(
        provider: &RootProvider<N>,
        number: u64,
    ) -> anyhow::Result<Option<N::BlockResponse>> {
        provider.get_block_by_number(number.into()).full().await.map_err(|error| match error {
            // The default message repeats the whole block.
            RpcError::DeserError { err, .. } => {
                anyhow::Error::new(err).context("failed to decode block")
            }
            error => error.into(),
        })
    }
}

#[cfg(test)]
mod tests {
    use alloy_network::Ethereum;
    use axum::{Router, http::StatusCode, routing::post};
    use rstest::rstest;
    use tokio::net::TcpListener;

    use super::*;

    /// Serves one fixed response and returns a credential-bearing URL for it.
    async fn serve(status: StatusCode, body: &'static str) -> RpcUrl {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let app = Router::new().route("/secret-key", post(move || async move { (status, body) }));
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        format!("http://{address}/secret-key").parse().unwrap()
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

    #[tokio::test]
    async fn connection_errors_name_the_cause_but_not_the_url() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        drop(listener);
        let url = format!("http://{address}/secret-key").parse().unwrap();
        let error = format!("{:?}", block_number_error(&url, Rpc::PROBE_TIMEOUT).await);
        assert!(error.contains("refused"), "{error}");
        assert!(!error.contains("secret-key"), "{error}");
    }

    #[tokio::test]
    async fn unresponsive_endpoints_time_out() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}/secret-key", listener.local_addr().unwrap()).parse().unwrap();
        let error = block_number_error(&url, Duration::from_millis(50)).await.to_string();
        assert!(error.contains("timed out"), "{error}");
    }
}
