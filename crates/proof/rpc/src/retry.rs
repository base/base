//! Retrying HTTP transport layer for read-only proof RPC clients.

use std::task::{Context, Poll};

use alloy_json_rpc::{ErrorPayload, RequestPacket, ResponsePacket};
use alloy_transport::{TransportError, TransportErrorKind, TransportFut};
use backon::{BackoffBuilder, DefaultSleeper, Sleeper};
use base_retry::RetryConfig;
use tower::Service;
use tracing::debug;

use crate::{HttpResponsePacket, RedactingTransport};

/// EIP-1474 JSON-RPC error code for EVM execution reverts.
const EXECUTION_REVERTED_CODE: i64 = 3;

/// Tower [`Service`] transport wrapper that retries transient failures on read-only RPC calls
/// using exponential backoff configured by [`RetryConfig`].
///
/// Retries connection, timeout, request, and body failures in the HTTP client, dropped backends,
/// missing batch responses, HTTP 408/429 and 5xx responses other than 501 (including non-2xx
/// responses carrying JSON-RPC error bodies), and Alloy-classified retryable JSON-RPC errors (such
/// as rate limits and `header not found`) across single and batch packets. Execution reverts and
/// non-retryable application errors are never retried.
///
/// Only attach this transport to read-only RPC clients; never use it on transaction submission
/// providers.
#[derive(Debug, Clone)]
pub struct RetryingTransport {
    inner: RedactingTransport,
    retry_config: RetryConfig,
}

impl RetryingTransport {
    /// Creates a new retrying transport wrapping `inner` with the given [`RetryConfig`].
    pub const fn new(inner: RedactingTransport, retry_config: RetryConfig) -> Self {
        Self { inner, retry_config }
    }

    /// Returns whether an HTTP `status` code represents a transient failure safe to retry.
    pub const fn is_retryable_http_status(status: u16) -> bool {
        matches!(status, 408 | 429) || (status >= 500 && status < 600 && status != 501)
    }

    /// Returns whether `payload` reports an EVM execution revert.
    pub fn is_execution_revert(payload: &ErrorPayload) -> bool {
        const REVERT: &[u8] = b"revert";
        payload.code == EXECUTION_REVERTED_CODE
            || payload
                .message
                .as_bytes()
                .windows(REVERT.len())
                .any(|window| window.eq_ignore_ascii_case(REVERT))
    }

    /// Returns whether `payload` is a transient JSON-RPC error safe to retry on read calls.
    ///
    /// Execution reverts (`code == 3` or any revert message) are never retried, even when a
    /// contract revert reason contains rate-limit phrasing.
    pub fn should_retry_payload(payload: &ErrorPayload) -> bool {
        !Self::is_execution_revert(payload) && payload.is_retry_err()
    }

    /// Returns whether an HTTP JSON-RPC response packet should be retried.
    ///
    /// Execution reverts are never retried, even when wrapped in a non-2xx HTTP status. Otherwise
    /// retryable HTTP statuses (408/429/5xx except 501) and retryable JSON-RPC error payloads in
    /// single or batch responses trigger a retry.
    pub fn should_retry_response(response: &HttpResponsePacket) -> bool {
        if response.packet.iter_errors().any(Self::is_execution_revert) {
            return false;
        }
        Self::is_retryable_http_status(response.status)
            || response.packet.iter_errors().any(Self::should_retry_payload)
    }

    /// Returns whether `error` is a transient transport or JSON-RPC failure safe to retry.
    pub fn should_retry_error(error: &TransportError) -> bool {
        match error {
            TransportError::ErrorResp(payload) => Self::should_retry_payload(payload),
            TransportError::Transport(kind) => {
                if let Some(http) = kind.as_http_error() {
                    return Self::is_retryable_http_status(http.status);
                }
                match kind {
                    TransportErrorKind::Custom(error) => {
                        error.downcast_ref::<reqwest::Error>().is_some_and(|err| {
                            !err.is_builder()
                                && (err.is_connect()
                                    || err.is_timeout()
                                    || err.is_request()
                                    || err.is_body())
                        })
                    }
                    TransportErrorKind::BackendGone
                    | TransportErrorKind::MissingBatchResponse(_) => true,
                    _ => false,
                }
            }
            _ => false,
        }
    }
}

impl Service<RequestPacket> for RetryingTransport {
    type Response = ResponsePacket;
    type Error = TransportError;
    type Future = TransportFut<'static>;

    fn poll_ready(&mut self, cx: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
        self.inner.poll_ready(cx)
    }

    fn call(&mut self, req: RequestPacket) -> Self::Future {
        let inner = self.inner.clone();
        let retry_config = self.retry_config;
        let max_delay = retry_config.normalized_max_delay();

        Box::pin(async move {
            let mut backoff = retry_config.to_backoff_builder().build();
            let sleeper = DefaultSleeper::default();

            loop {
                let attempt = inner.send_http_request(req.clone()).await;
                let retry_after = match &attempt {
                    Ok(response) if Self::should_retry_response(response) => response.retry_after,
                    Err(error) if Self::should_retry_error(error) => {
                        error.as_transport_err().and_then(TransportErrorKind::retry_after)
                    }
                    _ => return attempt.map(|response| response.packet),
                };

                let Some(delay) = backoff.next() else {
                    return attempt.map(|response| response.packet);
                };

                let delay = retry_after.map_or(delay, |hint| delay.max(hint)).min(max_delay);
                let methods = RedactingTransport::method_names_display(&req);
                match &attempt {
                    Ok(response) => {
                        let first_error = response.packet.as_error();
                        debug!(
                            status = response.status,
                            error_code = first_error.map(|err| err.code),
                            error_message = first_error.map(|err| err.message.as_ref()),
                            delay = ?delay,
                            %methods,
                            "retrying RPC read"
                        );
                    }
                    Err(error) => {
                        debug!(
                            error = %error,
                            delay = ?delay,
                            %methods,
                            "retrying RPC read"
                        );
                    }
                }

                sleeper.sleep(delay).await;
            }
        })
    }
}

#[cfg(test)]
mod tests {
    use std::{
        collections::VecDeque,
        net::SocketAddr,
        sync::{
            Arc,
            atomic::{AtomicUsize, Ordering},
        },
        time::Duration,
    };

    use alloy_json_rpc::{Id, Response, ResponsePayload};
    use alloy_network::Ethereum;
    use alloy_provider::{Provider, RootProvider};
    use serde_json::value::to_raw_value;
    use tokio::{
        io::{AsyncReadExt, AsyncWriteExt},
        net::{TcpListener, TcpStream},
        task::JoinHandle,
    };
    use url::Url;

    use super::*;
    use crate::RpcClientConfig;

    type MockResponder = Box<dyn FnOnce(Vec<u8>) -> Vec<u8> + Send>;

    async fn read_http_request_body(stream: &mut TcpStream) -> Vec<u8> {
        let mut buf = Vec::new();
        let mut chunk = [0u8; 1024];
        let header_end = loop {
            let n = stream.read(&mut chunk).await.expect("read request headers");
            assert!(n > 0, "unexpected EOF before end of HTTP headers");
            buf.extend_from_slice(&chunk[..n]);
            if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                break pos + 4;
            }
        };
        let headers = String::from_utf8_lossy(&buf[..header_end]);
        let content_length = headers
            .lines()
            .find_map(|line| {
                let (name, value) = line.split_once(':')?;
                name.eq_ignore_ascii_case("content-length")
                    .then(|| value.trim().parse::<usize>().ok())
                    .flatten()
            })
            .unwrap_or(0);
        while buf.len() < header_end + content_length {
            let n = stream.read(&mut chunk).await.expect("read request body");
            assert!(n > 0, "unexpected EOF before end of HTTP body");
            buf.extend_from_slice(&chunk[..n]);
        }
        buf.split_off(header_end)
    }

    async fn spawn_http_sequence(
        responders: Vec<MockResponder>,
    ) -> (SocketAddr, Arc<AtomicUsize>, JoinHandle<()>) {
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind loopback");
        let addr = listener.local_addr().expect("local addr");
        let calls = Arc::new(AtomicUsize::new(0));
        let server_calls = Arc::clone(&calls);
        let mut queue = VecDeque::from(responders);

        let handle = tokio::spawn(async move {
            while let Some(respond) = queue.pop_front() {
                let (mut stream, _) = listener.accept().await.expect("accept connection");
                server_calls.fetch_add(1, Ordering::SeqCst);
                let body = read_http_request_body(&mut stream).await;
                stream.write_all(&respond(body)).await.expect("write mock response");
                let _ = stream.shutdown().await;
            }
        });

        (addr, calls, handle)
    }

    fn http_response(status: &str, extra_headers: &str, body: &str) -> Vec<u8> {
        format!(
            "HTTP/1.1 {status}\r\n{extra_headers}content-length: {}\r\nconnection: close\r\n\r\n{body}",
            body.len()
        )
        .into_bytes()
    }

    fn json_rpc_error_body(req_body: &[u8], code: i64, message: &str) -> String {
        let json: serde_json::Value =
            serde_json::from_slice(req_body).expect("valid json-rpc request");
        format!(
            r#"{{"jsonrpc":"2.0","id":{},"error":{{"code":{code},"message":"{message}"}}}}"#,
            json["id"]
        )
    }

    fn json_rpc_result_body(req_body: &[u8], result: &str) -> String {
        let json: serde_json::Value =
            serde_json::from_slice(req_body).expect("valid json-rpc request");
        format!(r#"{{"jsonrpc":"2.0","id":{},"result":"{result}"}}"#, json["id"])
    }

    fn fast_retry(max_attempts: u32) -> RetryConfig {
        RetryConfig::new(max_attempts, Duration::from_millis(1), Duration::from_millis(10))
    }

    fn retrying_provider(addr: SocketAddr, retry_config: RetryConfig) -> RootProvider<Ethereum> {
        let url = Url::parse(&format!("http://{addr}")).expect("valid url");
        let client = RpcClientConfig::new(url)
            .with_timeout(Duration::from_secs(2))
            .with_retry_config(retry_config)
            .build_retrying_client()
            .expect("build retrying client");
        RootProvider::new(client)
    }

    fn ok_response(id: u64, hex_value: &str) -> Response {
        Response {
            id: Id::Number(id),
            payload: ResponsePayload::Success(to_raw_value(hex_value).expect("serialize result")),
        }
    }

    fn error_response(id: u64, code: i64, message: &str) -> Response {
        Response {
            id: Id::Number(id),
            payload: ResponsePayload::Failure(ErrorPayload {
                code,
                message: message.to_string().into(),
                data: None,
            }),
        }
    }

    #[test]
    fn classifies_http_status_codes() {
        for (status, expected) in [
            (400, false),
            (401, false),
            (403, false),
            (404, false),
            (408, true),
            (422, false),
            (429, true),
            (500, true),
            (501, false),
            (502, true),
            (503, true),
            (504, true),
            (524, true),
            (599, true),
            (600, false),
        ] {
            for retry_after in [None, Some(Duration::from_secs(1))] {
                let err = TransportErrorKind::http_error_with_retry_after(
                    status,
                    String::new(),
                    retry_after,
                );
                assert_eq!(
                    RetryingTransport::should_retry_error(&err),
                    expected,
                    "status {status} with retry_after={retry_after:?}"
                );
            }
        }
    }

    #[test]
    fn classifies_json_rpc_error_payloads() {
        for (code, message, expected) in [
            // Retryable rate limits and transient node errors
            (429, "too many requests", true),
            (-32005, "project rate limit exceeded", true),
            (-32016, "rate limit reached", true),
            (-32055, "cloudflare error", true),
            (-32000, "header not found", true),
            (-32603, "precondition failure", true),
            // Execution reverts must never retry, even with rate-limit words in reason
            (3, "execution reverted", false),
            (3, "execution reverted: rate limit exceeded", false),
            (-32000, "execution reverted: too many requests", false),
            (-32000, "VM Exception: revert rate limit", false),
            // Application / non-transient JSON-RPC errors
            (-32000, "block not found", false),
            (-32000, "sync status unavailable", false),
            (-32601, "method not found", false),
            (-32602, "invalid params", false),
        ] {
            let err = TransportError::ErrorResp(ErrorPayload {
                code,
                message: message.into(),
                data: None,
            });
            assert_eq!(
                RetryingTransport::should_retry_error(&err),
                expected,
                "code={code}, message={message:?}"
            );
        }
    }

    #[test]
    fn classifies_http_response_packets() {
        let packet_503_json_rpc = HttpResponsePacket {
            packet: ResponsePacket::Single(error_response(1, -32000, "upstream unavailable")),
            status: 503,
            retry_after: Some(Duration::from_secs(2)),
        };
        assert!(RetryingTransport::should_retry_response(&packet_503_json_rpc));

        let packet_500_revert = HttpResponsePacket {
            packet: ResponsePacket::Single(error_response(1, 3, "execution reverted")),
            status: 500,
            retry_after: None,
        };
        assert!(!RetryingTransport::should_retry_response(&packet_500_revert));

        let packet_400_non_retryable = HttpResponsePacket {
            packet: ResponsePacket::Single(error_response(1, -32000, "filter not found")),
            status: 400,
            retry_after: None,
        };
        assert!(!RetryingTransport::should_retry_response(&packet_400_non_retryable));

        let batch_with_rate_limit = HttpResponsePacket {
            packet: ResponsePacket::Batch(vec![
                ok_response(1, "0x1"),
                error_response(2, -32005, "rate limit exceeded"),
            ]),
            status: 200,
            retry_after: None,
        };
        assert!(RetryingTransport::should_retry_response(&batch_with_rate_limit));

        let batch_with_revert = HttpResponsePacket {
            packet: ResponsePacket::Batch(vec![
                error_response(1, 3, "execution reverted"),
                error_response(2, -32005, "rate limit exceeded"),
            ]),
            status: 200,
            retry_after: None,
        };
        assert!(!RetryingTransport::should_retry_response(&batch_with_revert));
    }

    #[test]
    fn classifies_transport_kinds() {
        assert!(RetryingTransport::should_retry_error(&TransportErrorKind::backend_gone()));
        assert!(RetryingTransport::should_retry_error(
            &TransportErrorKind::missing_batch_response(Id::Number(1))
        ));
        assert!(!RetryingTransport::should_retry_error(&TransportErrorKind::non_retryable_str(
            "bad config"
        )));
        assert!(!RetryingTransport::should_retry_error(&TransportError::NullResp));
    }

    #[tokio::test]
    async fn retries_transient_http_and_json_rpc_errors_including_503_json_rpc_body() {
        let (addr, calls, server) = spawn_http_sequence(vec![
            Box::new(|_| http_response("429 Too Many Requests", "", "")),
            Box::new(|body| {
                let err = json_rpc_error_body(&body, -32000, "upstream unavailable");
                http_response("503 Service Unavailable", "content-type: application/json\r\n", &err)
            }),
            Box::new(|body| {
                let err = json_rpc_error_body(&body, -32005, "rate limit exceeded");
                http_response("200 OK", "content-type: application/json\r\n", &err)
            }),
            Box::new(|body| {
                let err = json_rpc_error_body(&body, -32000, "header not found");
                http_response("200 OK", "content-type: application/json\r\n", &err)
            }),
            Box::new(|body| {
                let ok = json_rpc_result_body(&body, "0x2105");
                http_response("200 OK", "content-type: application/json\r\n", &ok)
            }),
        ])
        .await;

        let provider = retrying_provider(addr, fast_retry(4));
        let chain_id = provider.get_chain_id().await.expect("should recover after retries");
        assert_eq!(chain_id, 0x2105);
        assert_eq!(calls.load(Ordering::SeqCst), 5);
        server.await.expect("server task");
    }

    #[tokio::test]
    async fn never_retries_execution_revert_or_non_retryable_errors() {
        let cases: Vec<(&str, MockResponder)> = vec![
            (
                "200 code 3 revert",
                Box::new(|body| {
                    let err = json_rpc_error_body(&body, 3, "execution reverted: rate limit");
                    http_response("200 OK", "content-type: application/json\r\n", &err)
                }),
            ),
            (
                "500 code 3 revert",
                Box::new(|body| {
                    let err = json_rpc_error_body(&body, 3, "execution reverted");
                    http_response(
                        "500 Internal Server Error",
                        "content-type: application/json\r\n",
                        &err,
                    )
                }),
            ),
            (
                "message revert",
                Box::new(|body| {
                    let err =
                        json_rpc_error_body(&body, -32000, "execution reverted: too many requests");
                    http_response("200 OK", "content-type: application/json\r\n", &err)
                }),
            ),
            (
                "400 non-retryable json-rpc",
                Box::new(|body| {
                    let err = json_rpc_error_body(&body, -32000, "block not found");
                    http_response("400 Bad Request", "content-type: application/json\r\n", &err)
                }),
            ),
            ("http 401", Box::new(|_| http_response("401 Unauthorized", "", ""))),
            ("http 501", Box::new(|_| http_response("501 Not Implemented", "", ""))),
        ];

        for (description, responder) in cases {
            let (addr, calls, server) = spawn_http_sequence(vec![responder]).await;
            let provider = retrying_provider(addr, fast_retry(3));

            let _ = provider.get_chain_id().await.expect_err(description);
            assert_eq!(calls.load(Ordering::SeqCst), 1, "must not retry {description}");
            server.await.expect("server task");
        }
    }

    #[tokio::test]
    async fn respects_max_attempts_and_zero_retries() {
        let (addr, calls, server) =
            spawn_http_sequence(vec![Box::new(|_| http_response("502 Bad Gateway", "", ""))]).await;

        let provider = retrying_provider(addr, fast_retry(0));
        let err = provider.get_chain_id().await.expect_err("502 should fail");
        assert_eq!(
            err.as_transport_err().and_then(|k| k.as_http_error()).map(|h| h.status),
            Some(502)
        );
        assert_eq!(calls.load(Ordering::SeqCst), 1, "max_attempts=0 must not retry");
        server.await.expect("server task");
    }

    #[tokio::test]
    async fn exhausted_retryable_json_rpc_error_preserves_error_payload() {
        let (addr, calls, server) = spawn_http_sequence(vec![
            Box::new(|body| {
                let err = json_rpc_error_body(&body, -32000, "upstream unavailable");
                http_response("503 Service Unavailable", "content-type: application/json\r\n", &err)
            }),
            Box::new(|body| {
                let err = json_rpc_error_body(&body, -32000, "upstream unavailable");
                http_response("503 Service Unavailable", "content-type: application/json\r\n", &err)
            }),
        ])
        .await;

        let provider = retrying_provider(addr, fast_retry(1));
        let err = provider.get_chain_id().await.expect_err("exhausted retries should fail");
        let payload = err.as_error_resp().expect("should preserve ErrorResp");
        assert_eq!(payload.code, -32000);
        assert_eq!(payload.message, "upstream unavailable");
        assert_eq!(calls.load(Ordering::SeqCst), 2);
        server.await.expect("server task");
    }

    #[tokio::test]
    async fn retries_batch_with_retryable_error_and_preserves_non_retryable_batch() {
        let (addr, calls, server) = spawn_http_sequence(vec![
            Box::new(|body| {
                let reqs: Vec<serde_json::Value> =
                    serde_json::from_slice(&body).expect("batch request");
                let resp = serde_json::json!([
                    {"jsonrpc": "2.0", "id": reqs[0]["id"], "result": "0x2105"},
                    {"jsonrpc": "2.0", "id": reqs[1]["id"], "error": {"code": -32005, "message": "rate limit exceeded"}}
                ])
                .to_string();
                http_response("200 OK", "content-type: application/json\r\n", &resp)
            }),
            Box::new(|body| {
                let reqs: Vec<serde_json::Value> =
                    serde_json::from_slice(&body).expect("batch request");
                let resp = serde_json::json!([
                    {"jsonrpc": "2.0", "id": reqs[0]["id"], "result": "0x2105"},
                    {"jsonrpc": "2.0", "id": reqs[1]["id"], "error": {"code": -32000, "message": "block not found"}}
                ])
                .to_string();
                http_response("200 OK", "content-type: application/json\r\n", &resp)
            }),
        ])
        .await;

        let url = Url::parse(&format!("http://{addr}")).expect("valid url");
        let client = RpcClientConfig::new(url)
            .with_timeout(Duration::from_secs(2))
            .with_retry_config(fast_retry(2))
            .build_retrying_client()
            .expect("build retrying client");

        let mut batch = client.new_batch();
        let chain_id_call =
            batch.add_call::<_, alloy_primitives::U64>("eth_chainId", &()).expect("add first");
        let block_call =
            batch.add_call::<_, alloy_primitives::U64>("eth_blockNumber", &()).expect("add second");

        batch.send().await.expect("batch response should be delivered");
        assert_eq!(
            chain_id_call.await.expect("first item succeeded"),
            alloy_primitives::U64::from(0x2105)
        );
        let err = block_call.await.expect_err("second item returned non-retryable error");
        assert_eq!(err.as_error_resp().map(|e| e.code), Some(-32000));
        assert_eq!(calls.load(Ordering::SeqCst), 2);
        server.await.expect("server task");
    }

    #[tokio::test]
    async fn respects_retry_after_bounded_by_max_delay_for_empty_and_json_rpc_429() {
        let max_delay = Duration::from_millis(80);
        for (label, first_response) in [
            (
                "empty 429 body",
                Box::new(|_: Vec<u8>| {
                    http_response("429 Too Many Requests", "retry-after: 1\r\n", "")
                }) as MockResponder,
            ),
            (
                "json-rpc 429 body",
                Box::new(|body: Vec<u8>| {
                    let err = json_rpc_error_body(&body, -32005, "rate limit exceeded");
                    http_response(
                        "429 Too Many Requests",
                        "retry-after: 1\r\ncontent-type: application/json\r\n",
                        &err,
                    )
                }) as MockResponder,
            ),
        ] {
            let (addr, calls, server) = spawn_http_sequence(vec![
                first_response,
                Box::new(|body| {
                    let ok = json_rpc_result_body(&body, "0x1");
                    http_response("200 OK", "content-type: application/json\r\n", &ok)
                }),
            ])
            .await;

            let config = RetryConfig::new(1, Duration::from_millis(1), max_delay);
            let provider = retrying_provider(addr, config);

            let started = tokio::time::Instant::now();
            let chain_id = provider.get_chain_id().await.expect(label);
            let elapsed = started.elapsed();
            assert_eq!(chain_id, 1, "{label}");
            assert_eq!(calls.load(Ordering::SeqCst), 2, "{label}");
            assert!(
                elapsed >= max_delay && elapsed < Duration::from_millis(500),
                "{label}: expected elapsed in [{max_delay:?}, 500ms), got {elapsed:?}"
            );
            server.await.expect("server task");
        }
    }

    #[tokio::test]
    async fn retries_http_timeout_and_recovers_over_redacting_transport() {
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind loopback");
        let addr = listener.local_addr().expect("local addr");
        let calls = Arc::new(AtomicUsize::new(0));
        let server_calls = Arc::clone(&calls);

        let (done_tx, done_rx) = tokio::sync::oneshot::channel::<()>();
        let server = tokio::spawn(async move {
            let (stalled_stream, _) = listener.accept().await.expect("accept first");
            server_calls.fetch_add(1, Ordering::SeqCst);
            let hold = tokio::spawn(async move {
                let _stream = stalled_stream;
                let _ = done_rx.await;
            });

            let (mut stream, _) = listener.accept().await.expect("accept retry");
            server_calls.fetch_add(1, Ordering::SeqCst);
            let body = read_http_request_body(&mut stream).await;
            let ok = json_rpc_result_body(&body, "0x2105");
            let resp = http_response("200 OK", "content-type: application/json\r\n", &ok);
            stream.write_all(&resp).await.expect("write response");
            let _ = stream.shutdown().await;
            hold.await.expect("hold task");
        });

        let url = Url::parse(&format!("http://{addr}")).expect("valid url");
        let client = RpcClientConfig::new(url)
            .with_timeout(Duration::from_millis(100))
            .with_retry_config(RetryConfig::new(
                1,
                Duration::from_millis(1),
                Duration::from_millis(5),
            ))
            .build_retrying_client()
            .expect("build retrying client");
        let provider = RootProvider::<Ethereum>::new(client);

        let chain_id = provider.get_chain_id().await.expect("retry after timeout should succeed");
        assert_eq!(chain_id, 0x2105);
        assert_eq!(calls.load(Ordering::SeqCst), 2);
        let _ = done_tx.send(());
        server.await.expect("server task");
    }
}
