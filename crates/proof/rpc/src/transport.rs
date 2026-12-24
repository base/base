//! Redacting HTTP transport that strips endpoint URL credentials from errors and spans.

use std::{
    fmt,
    sync::Arc,
    task::{Context, Poll},
    time::Duration,
};

use alloy_json_rpc::{RequestPacket, ResponsePacket};
use alloy_transport::{
    RpcError as AlloyRpcError, TransportError, TransportErrorKind, TransportFut, TransportResult,
};
use reqwest::{Client, header::RETRY_AFTER};
use serde::de::Error as _;
use tower::Service;
use tracing::{Instrument, debug, debug_span};
use url::Url;

const REDACTED_BODY: &str = "<redacted response body>";
const BODY_READ_FAILED: &str = "<failed to read response body>";
const BODY_READ_TIMED_OUT: &str = "<failed to read response body: timeout>";

/// Parsed JSON-RPC response packet paired with HTTP metadata from [`RedactingTransport`].
#[derive(Debug)]
pub struct RedactedHttpResponse {
    /// Parsed JSON-RPC response packet.
    pub packet: ResponsePacket,
    /// HTTP status code returned by the server.
    pub status: u16,
    /// Parsed `Retry-After` header duration, if present and valid.
    pub retry_after: Option<Duration>,
}

/// Tower [`Service`] HTTP transport backed by [`Client`] that redacts endpoint credentials,
/// paths, and queries to origin-only in tracing spans, `Debug` output, and transport errors.
///
/// Preserves Alloy HTTP semantics (`Retry-After`, non-2xx JSON-RPC error pass-through, and
/// `reqwest::Error` downcasting) without emitting Alloy's raw-URL `ReqwestTransport` span or
/// exposing unredacted error response bodies.
#[derive(Clone)]
pub struct RedactingTransport {
    client: Client,
    url: Url,
    origin: Arc<str>,
}

impl fmt::Debug for RedactingTransport {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("RedactingTransport").field("origin", &self.origin).finish_non_exhaustive()
    }
}

impl RedactingTransport {
    /// Creates a new [`Self`] using the given `reqwest` client and RPC endpoint URL.
    pub fn new(client: Client, url: Url) -> Self {
        let origin: Arc<str> = url.origin().ascii_serialization().into();
        Self { client, url, origin }
    }

    /// Returns the redacted origin (`scheme://host[:port]`) of this transport's endpoint.
    pub fn origin(&self) -> &str {
        &self.origin
    }

    /// Replaces the URL attached to a `reqwest::Error` with its origin (`scheme://host[:port]`),
    /// or removes the URL altogether when the origin is opaque or absent.
    fn redact_reqwest_error(err: reqwest::Error) -> reqwest::Error {
        let origin = err.url().and_then(|url| Url::parse(&url.origin().ascii_serialization()).ok());
        match origin {
            Some(origin_url) => err.with_url(origin_url),
            None => err.without_url(),
        }
    }

    /// Formats up to three JSON-RPC method names from `req` for tracing fields.
    pub fn method_names_display(req: &RequestPacket) -> impl fmt::Display + '_ {
        fmt::from_fn(|f| {
            for (idx, method) in req.method_names().take(3).enumerate() {
                if idx > 0 {
                    f.write_str(", ")?;
                }
                f.write_str(method)?;
            }
            Ok(())
        })
    }

    /// Sends `req` and returns the parsed JSON-RPC response along with HTTP status and `Retry-After`
    /// metadata so retrying transports can classify non-2xx JSON-RPC error responses.
    pub async fn send_http_request(
        &self,
        req: &RequestPacket,
    ) -> TransportResult<RedactedHttpResponse> {
        let span = debug_span!(
            "RedactingTransport",
            origin = %self.origin,
            method_names = %Self::method_names_display(req),
        );
        self.send_request(req).instrument(span.or_current()).await
    }

    async fn send_request(&self, req: &RequestPacket) -> TransportResult<RedactedHttpResponse> {
        let resp = self
            .client
            .post(self.url.clone())
            .json(req)
            .headers(req.headers())
            .send()
            .await
            .map_err(|err| TransportErrorKind::custom(Self::redact_reqwest_error(err)))?;

        let status = resp.status();
        let retry_after = resp
            .headers()
            .get(RETRY_AFTER)
            .and_then(|value| value.to_str().ok())
            .and_then(|value| value.trim().parse().ok())
            .map(Duration::from_secs);

        debug!(%status, "received response from server");

        let body = match resp.bytes().await {
            Ok(body) => body,
            Err(err) if !status.is_success() => {
                let err = Self::redact_reqwest_error(err);
                let body = if err.is_timeout() { BODY_READ_TIMED_OUT } else { BODY_READ_FAILED };
                debug!(%status, error = %err, "failed to read error response body");
                return Err(TransportErrorKind::http_error_with_retry_after(
                    status.as_u16(),
                    body.to_string(),
                    retry_after,
                ));
            }
            Err(err) => {
                return Err(TransportErrorKind::custom(Self::redact_reqwest_error(err)));
            }
        };

        debug!(bytes = body.len(), "retrieved response body");

        if !status.is_success() {
            if let Ok(packet) = serde_json::from_slice::<ResponsePacket>(&body)
                && packet.is_error()
            {
                return Ok(RedactedHttpResponse { packet, status: status.as_u16(), retry_after });
            }
            return Err(TransportErrorKind::http_error_with_retry_after(
                status.as_u16(),
                Self::redact_body(!body.is_empty()),
                retry_after,
            ));
        }

        let packet = serde_json::from_slice(&body).map_err(|err| AlloyRpcError::DeserError {
            err: Self::redact_packet_deser_error(err),
            text: Self::redact_body(!body.is_empty()),
        })?;
        Ok(RedactedHttpResponse { packet, status: status.as_u16(), retry_after })
    }

    fn redact_body(has_content: bool) -> String {
        if has_content { REDACTED_BODY.to_string() } else { String::new() }
    }

    /// Collapses `Data` errors from untrusted HTTP 200 `ResponsePacket` bodies (which can echo
    /// bare JSON string values via `Visitor::visit_str`), while keeping static syntax/EOF
    /// diagnostics.
    fn redact_packet_deser_error(err: serde_json::Error) -> serde_json::Error {
        if err.is_syntax() || err.is_eof() {
            return err;
        }
        serde_json::Error::custom(format!(
            "{:?} error at line {} column {}",
            err.classify(),
            err.line(),
            err.column()
        ))
    }
}

impl Service<RequestPacket> for RedactingTransport {
    type Response = ResponsePacket;
    type Error = TransportError;
    type Future = TransportFut<'static>;

    fn poll_ready(&mut self, _cx: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
        Poll::Ready(Ok(()))
    }

    fn call(&mut self, req: RequestPacket) -> Self::Future {
        let this = self.clone();
        Box::pin(async move { this.send_http_request(&req).await.map(|resp| resp.packet) })
    }
}

#[cfg(test)]
mod tests {
    use std::net::SocketAddr;

    use alloy_network::Ethereum;
    use alloy_provider::{Provider, RootProvider};
    use serde::Deserialize;
    use tokio::{io::AsyncWriteExt, net::TcpListener, sync::oneshot};
    use tracing::instrument::WithSubscriber;

    use super::*;
    use crate::{
        RpcClientConfig, RpcError,
        test_utils::{
            SpanCapture, http_response, read_http_request_body, req_id, spawn_http_server,
        },
    };

    const SECRETS: [&str; 4] = ["user", "pass", "secret-key", "token=abc"];

    fn secret_url(addr: SocketAddr) -> Url {
        Url::parse(&format!("http://user:pass@{addr}/v2/secret-key?token=abc")).expect("valid url")
    }

    fn assert_no_secrets(label: &str, text: &str) {
        for secret in SECRETS {
            assert!(!text.contains(secret), "leaked {secret} in {label}: {text}");
        }
    }

    fn find_reqwest_error<'a>(
        err: &'a (dyn std::error::Error + 'static),
    ) -> Option<&'a reqwest::Error> {
        let mut current = Some(err);
        while let Some(source) = current {
            if let Some(req_err) = source.downcast_ref::<reqwest::Error>() {
                return Some(req_err);
            }
            current = source.source();
        }
        None
    }

    fn test_provider(addr: SocketAddr, timeout: Duration) -> RootProvider<Ethereum> {
        let client = RpcClientConfig::new(secret_url(addr))
            .with_timeout(timeout)
            .build_client()
            .expect("build client");
        RootProvider::new(client)
    }

    #[tokio::test]
    async fn connect_error_redacts_url_and_preserves_reqwest_downcast() {
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind loopback");
        let addr = listener.local_addr().expect("local addr");
        drop(listener);

        let err = test_provider(addr, Duration::from_secs(2))
            .get_chain_id()
            .await
            .expect_err("closed port should fail");
        let display = err.to_string();
        assert!(display.contains(&format!("http://{addr}")), "missing origin: {display}");
        assert_no_secrets("connect display", &display);
        assert_no_secrets("connect debug", &format!("{err:?}"));
        assert!(
            find_reqwest_error(&err).is_some_and(reqwest::Error::is_connect),
            "expected reqwest connect error, got: {err:?}"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn timeout_error_redacts_url_and_preserves_reqwest_downcast() {
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind loopback");
        let addr = listener.local_addr().expect("local addr");

        let timeout = Duration::from_secs(1);
        let err = tokio::time::timeout(timeout * 2, test_provider(addr, timeout).get_chain_id())
            .await
            .expect("request should time out instead of hanging")
            .expect_err("stalled port should time out");
        let display = err.to_string();
        assert!(display.contains(&format!("http://{addr}")), "missing origin: {display}");
        assert_no_secrets("timeout display", &display);
        assert_no_secrets("timeout debug", &format!("{err:?}"));
        assert!(
            find_reqwest_error(&err).is_some_and(reqwest::Error::is_timeout),
            "expected reqwest timeout error, got: {err:?}"
        );
        drop(listener);
    }

    #[tokio::test]
    async fn non_2xx_error_redacts_body_and_preserves_retry_after() {
        let (addr, server) = spawn_http_server(|_| {
            http_response(
                "429 Too Many Requests",
                "retry-after: 7\r\n",
                "Cannot POST /v2/secret-key?token=abc (rate limited!)",
            )
        })
        .await;

        let err = test_provider(addr, Duration::from_secs(2))
            .get_chain_id()
            .await
            .expect_err("429 should fail");
        let display = err.to_string();
        assert!(display.contains("429"), "missing status: {display}");
        assert_eq!(
            err.as_transport_err().and_then(TransportErrorKind::retry_after),
            Some(Duration::from_secs(7)),
        );
        assert_no_secrets("429 display", &display);
        assert_no_secrets("429 debug", &format!("{err:?}"));
        assert_no_secrets("429 RpcError", &RpcError::from(err).to_string());
        server.await.expect("server task");
    }

    #[tokio::test]
    async fn truncated_non_2xx_body_preserves_read_failure_diagnostic() {
        let (addr, server) = spawn_http_server(|_| {
            b"HTTP/1.1 502 Bad Gateway\r\nretry-after: 3\r\ncontent-length: 100\r\nconnection: close\r\n\r\npartial"
                .to_vec()
        })
        .await;

        let err = test_provider(addr, Duration::from_secs(2))
            .get_chain_id()
            .await
            .expect_err("truncated 502 should fail");
        assert_eq!(
            err.as_transport_err().and_then(TransportErrorKind::retry_after),
            Some(Duration::from_secs(3)),
        );
        let rpc_display = RpcError::from(err).to_string();
        assert!(rpc_display.contains("502"), "missing status: {rpc_display}");
        assert!(rpc_display.contains(BODY_READ_FAILED), "missing diagnostic: {rpc_display}");
        assert_no_secrets("truncated 502", &rpc_display);
        server.await.expect("server task");
    }

    #[tokio::test]
    async fn stalled_non_2xx_body_preserves_timeout_diagnostic() {
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind loopback");
        let addr = listener.local_addr().expect("local addr");
        let (done_tx, done_rx) = oneshot::channel::<()>();
        let server = tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.expect("accept connection");
            let _ = read_http_request_body(&mut stream).await;
            stream
                .write_all(
                    b"HTTP/1.1 502 Bad Gateway\r\nretry-after: 4\r\ncontent-length: 100\r\nconnection: close\r\n\r\npartial",
                )
                .await
                .expect("write partial response");
            let _ = stream.flush().await;
            let _ = done_rx.await;
        });

        let err = test_provider(addr, Duration::from_millis(250))
            .get_chain_id()
            .await
            .expect_err("stalled 502 body should time out");
        let _ = done_tx.send(());
        assert_eq!(
            err.as_transport_err().and_then(TransportErrorKind::retry_after),
            Some(Duration::from_secs(4)),
        );
        let rpc_display = RpcError::from(err).to_string();
        assert!(rpc_display.contains("502"), "missing status: {rpc_display}");
        assert!(rpc_display.contains(BODY_READ_TIMED_OUT), "missing diagnostic: {rpc_display}");
        assert_no_secrets("stalled 502", &rpc_display);
        server.await.expect("server task");
    }

    #[tokio::test]
    async fn non_2xx_json_rpc_error_passes_through() {
        let (addr, server) = spawn_http_server(|req_body| {
            let id = req_id(&req_body);
            let body = format!(
                r#"{{"jsonrpc":"2.0","id":{id},"error":{{"code":-32000,"message":"filter not found"}}}}"#
            );
            http_response("400 Bad Request", "content-type: application/json\r\n", &body)
        })
        .await;

        let err = test_provider(addr, Duration::from_secs(2))
            .get_chain_id()
            .await
            .expect_err("JSON-RPC error should fail");
        let payload = err.as_error_resp().expect("expected ErrorResp on non-2xx JSON-RPC error");
        assert_eq!(payload.code, -32000);
        assert_eq!(payload.message, "filter not found");
        server.await.expect("server task");
    }

    #[tokio::test]
    async fn non_json_rpc_200_body_is_redacted() {
        for body in [
            r#"{"code":404,"message":"POST /v2/secret-key?token=abc not found"}"#,
            "<html>Cannot POST /v2/secret-key?token=abc</html>",
            "\"https://user:pass@l1.example.com/v2/secret-key?token=abc\"",
        ] {
            let (addr, server) =
                spawn_http_server(move |_| http_response("200 OK", "", body)).await;
            let err = test_provider(addr, Duration::from_secs(2))
                .get_chain_id()
                .await
                .expect_err("non-JSON-RPC 200 should fail");
            assert!(
                matches!(err, AlloyRpcError::DeserError { .. }),
                "expected DeserError: {err:?}"
            );
            assert_no_secrets("deser display", &err.to_string());
            assert_no_secrets("deser debug", &format!("{err:?}"));
            assert_no_secrets("deser RpcError", &RpcError::from(err).to_string());
            server.await.expect("server task");
        }
    }

    #[tokio::test]
    async fn result_level_schema_diagnostics_are_preserved() {
        #[derive(Debug, Deserialize)]
        struct Expected {
            #[serde(rename = "withdrawals_root")]
            _withdrawals_root: u64,
        }

        for (result_json, expected_diag) in [
            (r#"{"other":1}"#, "missing field `withdrawals_root`"),
            (r#"{"withdrawals_root":"not-a-u64"}"#, "invalid type: string"),
        ] {
            let (addr, server) = spawn_http_server(move |req_body| {
                let id = req_id(&req_body);
                let body = format!(r#"{{"jsonrpc":"2.0","id":{id},"result":{result_json}}}"#);
                http_response("200 OK", "content-type: application/json\r\n", &body)
            })
            .await;
            let rpc_err = test_provider(addr, Duration::from_secs(2))
                .raw_request::<_, Expected>("eth_chainId".into(), ())
                .await
                .map_err(RpcError::from)
                .expect_err("schema mismatch should fail");
            let display = rpc_err.to_string();
            assert!(
                display.contains(expected_diag),
                "lost schema diagnostic `{expected_diag}`: {display}"
            );
            server.await.expect("server task");
        }
    }

    #[tokio::test]
    async fn call_span_redacts_url_and_records_methods() {
        // With no global default subscriber in unit tests, `tracing-core`'s `has_just_one`
        // optimization can let parallel subscriber-less test threads cache `Interest::never()` on
        // `RedactingTransport`'s callsite. Keeping a second `Dispatch` alive for this test forces
        // multi-dispatcher interest evaluation while `capture` is active.
        let _multi_dispatch_guard =
            tracing::Dispatch::new(tracing::subscriber::NoSubscriber::default());
        let (capture, spans) = SpanCapture::new();
        let (addr, server) = spawn_http_server(|_| {
            http_response("404 Not Found", "", "Cannot POST /v2/secret-key?token=abc")
        })
        .await;

        let _ = test_provider(addr, Duration::from_secs(2))
            .get_chain_id()
            .with_subscriber(capture)
            .await;

        let recorded = spans.lock().expect("lock spans").join("\n");
        assert!(recorded.contains("RedactingTransport("), "missing transport span: {recorded}");
        assert!(recorded.contains(&format!("http://{addr}")), "missing origin: {recorded}");
        assert!(recorded.contains("method_names=eth_chainId"), "missing method_names: {recorded}");
        assert_no_secrets("spans", &recorded);
        server.await.expect("server task");
    }

    #[tokio::test]
    async fn opaque_origin_error_strips_url() {
        let url = Url::parse("data:text/plain,secret-key?token=abc").expect("valid data url");
        let client = RpcClientConfig::new(url).build_client().expect("build client");
        let err = RootProvider::<Ethereum>::new(client)
            .get_chain_id()
            .await
            .expect_err("unsupported data scheme should fail");
        let req_err = find_reqwest_error(&err).expect("reqwest error downcast should be preserved");
        assert!(req_err.url().is_none(), "opaque origin URL should be cleared");
        assert_no_secrets("display", &err.to_string());
        assert_no_secrets("debug", &format!("{err:?}"));
        assert_no_secrets("RpcError", &RpcError::from(err).to_string());
    }

    #[test]
    fn debug_redacts_endpoint_url_to_origin() {
        let url = Url::parse("https://user:pass@l1.example.com:8545/v2/secret-key?token=abc")
            .expect("valid url");
        let debug = format!("{:?}", RedactingTransport::new(Client::new(), url));
        assert!(debug.contains("https://l1.example.com:8545"), "missing origin in {debug}");
        assert_no_secrets("debug", &debug);
    }
}
