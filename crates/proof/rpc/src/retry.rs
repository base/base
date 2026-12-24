//! Retrying HTTP transport layer for read-only proof RPC clients.

use std::{
    collections::hash_map::RandomState,
    fmt,
    hash::BuildHasher,
    sync::Arc,
    task::{Context, Poll},
    time::Duration,
};

use alloy_json_rpc::{ErrorPayload, RequestPacket, ResponsePacket};
use alloy_transport::{TransportError, TransportErrorKind, TransportFut};
use backon::{BackoffBuilder, DefaultSleeper, Sleeper};
use base_retry::RetryConfig;
use tower::Service;
use tracing::{debug, warn};

use crate::{RedactingTransport, RpcError};

/// EIP-1474 JSON-RPC error code for EVM execution reverts.
const EXECUTION_REVERTED_CODE: i64 = 3;

/// Standard JSON-RPC 2.0 deterministic protocol error codes (parse error, invalid request, method
/// not found, invalid params) that must never be retried even when wrapped in a 5xx HTTP status.
const NON_RETRYABLE_JSON_RPC_CODES: &[i64] = &[-32700, -32600, -32601, -32602];

/// Maximum positive jitter added to a clamped `Retry-After` hint, expressed as `hint / divisor`
/// (up to +25%) to prevent concurrent callers from synchronizing into retry waves.
const RETRY_AFTER_MAX_JITTER_DIVISOR: u32 = 4;

/// JSON-RPC method prefixes for transaction, bundle, and user-operation submissions that must
/// never be replayed automatically.
const NON_IDEMPOTENT_METHOD_PREFIXES: &[&str] = &["eth_send", "mev_send", "personal_send"];

/// Classification of why [`RetryingTransport`] scheduled a retry attempt.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RetryReason {
    /// Retryable HTTP status code (`408`, `429`, or `5xx` other than `501`).
    HttpStatus,
    /// Retryable JSON-RPC error payload on a non-retryable HTTP status (for example HTTP 200).
    JsonRpc,
    /// Transient HTTP transport failure (connect, timeout, request, or body read error).
    Transport,
}

impl RetryReason {
    /// Returns the Prometheus `reason` label value for this retry classification.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::HttpStatus => "http_status",
            Self::JsonRpc => "json_rpc",
            Self::Transport => "transport",
        }
    }
}

/// Prometheus counter metadata for [`RetryingTransport`].
#[derive(Debug, Clone)]
pub struct RetryMetrics {
    metric_name: Arc<str>,
    client: Arc<str>,
}

impl RetryMetrics {
    /// Creates retry counter metadata emitting `{prefix}_rpc_retries_total` labeled by `client`.
    pub fn new(prefix: &str, client: impl Into<Arc<str>>) -> Self {
        Self { metric_name: format!("{prefix}_rpc_retries_total").into(), client: client.into() }
    }

    /// Increments the retry counter for the given [`RetryReason`].
    pub fn record(&self, reason: RetryReason) {
        metrics::counter!(
            Arc::clone(&self.metric_name),
            "client" => Arc::clone(&self.client),
            "reason" => reason.as_str(),
        )
        .increment(1);
    }
}

/// Tower [`Service`] transport wrapper that retries transient failures on read-only RPC calls
/// using exponential backoff configured by [`RetryConfig`].
///
/// Retries connection, timeout, request, and body failures in the HTTP client, HTTP 408/429 and
/// 5xx responses other than 501 (including non-2xx responses carrying JSON-RPC error bodies), and
/// Alloy-classified retryable JSON-RPC errors (such as rate limits and `header not found`) on
/// single responses. HTTP 200 batch responses preserve per-item outcomes without replaying the
/// whole batch, while transport failures and retryable non-2xx responses replay the batch.
/// Execution reverts, deterministic JSON-RPC protocol errors (`-32700`, `-32600`, `-32601`,
/// `-32602`), and non-retryable application errors are never retried.
///
/// Only attach this transport to read-only RPC clients; never use it on transaction submission
/// providers. As defense in depth, requests containing transaction or bundle submission methods are
/// forwarded once without retries.
#[derive(Debug, Clone)]
pub struct RetryingTransport {
    inner: RedactingTransport,
    retry_config: RetryConfig,
    retries_metric: Option<RetryMetrics>,
}

impl RetryingTransport {
    /// Creates a new retrying transport wrapping `inner` with the given [`RetryConfig`].
    pub const fn new(inner: RedactingTransport, retry_config: RetryConfig) -> Self {
        Self { inner, retry_config, retries_metric: None }
    }

    /// Sets a Prometheus metrics prefix and client label on this transport.
    ///
    /// When set, each scheduled retry attempt increments `{prefix}_rpc_retries_total` labeled with
    /// `client` (for example `l1`, `l2`, or `rollup`) and `reason` (`http_status`, `json_rpc`, or
    /// `transport`).
    pub fn with_metrics_prefix(mut self, prefix: &str, client: impl Into<Arc<str>>) -> Self {
        self.retries_metric = Some(RetryMetrics::new(prefix, client));
        self
    }

    fn is_non_idempotent_method(method: &str) -> bool {
        NON_IDEMPOTENT_METHOD_PREFIXES.iter().any(|prefix| method.starts_with(prefix))
    }

    fn is_retryable_request(req: &RequestPacket) -> bool {
        !req.method_names().any(Self::is_non_idempotent_method)
    }

    fn non_idempotent_methods_display(req: &RequestPacket) -> impl fmt::Display + '_ {
        fmt::from_fn(|f| {
            let methods = req.method_names().filter(|m| Self::is_non_idempotent_method(m));
            for (idx, method) in methods.take(3).enumerate() {
                if idx > 0 {
                    f.write_str(", ")?;
                }
                f.write_str(method)?;
            }
            Ok(())
        })
    }

    const fn is_retryable_http_status(status: u16) -> bool {
        matches!(status, 408 | 429) || (status >= 500 && status < 600 && status != 501)
    }

    fn is_execution_revert(payload: &ErrorPayload) -> bool {
        const REVERT: &[u8] = b"revert";
        payload.code == EXECUTION_REVERTED_CODE
            || payload
                .message
                .as_bytes()
                .windows(REVERT.len())
                .any(|window| window.eq_ignore_ascii_case(REVERT))
    }

    fn is_non_retryable_payload(payload: &ErrorPayload) -> bool {
        Self::is_execution_revert(payload) || NON_RETRYABLE_JSON_RPC_CODES.contains(&payload.code)
    }

    fn should_retry_payload(payload: &ErrorPayload) -> bool {
        !Self::is_non_retryable_payload(payload) && payload.is_retry_err()
    }

    fn should_retry_response(packet: &ResponsePacket, status: u16) -> bool {
        if packet.iter_errors().any(Self::is_non_retryable_payload) {
            return false;
        }
        if Self::is_retryable_http_status(status) {
            return true;
        }
        match packet {
            ResponsePacket::Single(response) => {
                response.payload.as_error().is_some_and(Self::should_retry_payload)
            }
            ResponsePacket::Batch(_) => false,
        }
    }

    fn should_retry_error(error: &TransportError) -> bool {
        let TransportError::Transport(kind) = error else {
            return false;
        };
        if let Some(http) = kind.as_http_error() {
            return Self::is_retryable_http_status(http.status);
        }
        match kind {
            TransportErrorKind::Custom(error) => {
                error.downcast_ref::<reqwest::Error>().is_some_and(|err| {
                    err.is_connect() || err.is_timeout() || err.is_request() || err.is_body()
                })
            }
            _ => false,
        }
    }

    fn compute_retry_delay(
        backoff_delay: Duration,
        retry_after: Option<Duration>,
        max_delay: Duration,
        jitter_sample: u64,
    ) -> Duration {
        let Some(hint) = retry_after else {
            return backoff_delay;
        };
        let clamped_hint = hint.min(max_delay);
        if backoff_delay >= clamped_hint {
            return backoff_delay;
        }
        let max_jitter = clamped_hint / RETRY_AFTER_MAX_JITTER_DIVISOR;
        let jitter = u64::try_from(max_jitter.as_nanos())
            .ok()
            .and_then(|max_nanos| max_nanos.checked_add(1))
            .map_or(Duration::ZERO, |bound| Duration::from_nanos(jitter_sample % bound));
        clamped_hint.saturating_add(jitter)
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
        if !Self::is_retryable_request(&req) {
            return Box::pin(async move {
                let methods = Self::non_idempotent_methods_display(&req);
                warn!(
                    origin = %inner.origin(),
                    %methods,
                    "non-idempotent RPC method sent on read-only retrying transport; forwarding once without retries"
                );
                inner.send_http_request(&req).await.map(|resp| resp.packet)
            });
        }

        let retry_config = self.retry_config;
        let max_delay = retry_config.normalized_max_delay();
        let retries_metric = self.retries_metric.clone();

        Box::pin(async move {
            let mut backoff = retry_config.to_backoff_builder().build();
            let sleeper = DefaultSleeper::default();
            let mut retry_attempt: u32 = 0;

            loop {
                let attempt = inner.send_http_request(&req).await;
                let (retry_after, reason) = match &attempt {
                    Ok(response)
                        if Self::should_retry_response(&response.packet, response.status) =>
                    {
                        let reason = if Self::is_retryable_http_status(response.status) {
                            RetryReason::HttpStatus
                        } else {
                            RetryReason::JsonRpc
                        };
                        (response.retry_after, reason)
                    }
                    Err(error) if Self::should_retry_error(error) => {
                        let kind = error.as_transport_err();
                        let reason = if kind.and_then(TransportErrorKind::as_http_error).is_some() {
                            RetryReason::HttpStatus
                        } else {
                            RetryReason::Transport
                        };
                        (kind.and_then(TransportErrorKind::retry_after), reason)
                    }
                    _ => return attempt.map(|resp| resp.packet),
                };

                let Some(delay) = backoff.next() else {
                    return attempt.map(|resp| resp.packet);
                };

                retry_attempt = retry_attempt.saturating_add(1);
                if let Some(metric) = &retries_metric {
                    metric.record(reason);
                }
                let jitter_sample = RandomState::new().hash_one(retry_attempt);
                let delay = Self::compute_retry_delay(delay, retry_after, max_delay, jitter_sample);
                if tracing::enabled!(tracing::Level::DEBUG) {
                    let methods = RedactingTransport::method_names_display(&req);
                    match &attempt {
                        Ok(response) => {
                            let first_error = response.packet.iter_errors().next();
                            let error_message = first_error
                                .map(|err| RpcError::truncate_msg(err.message.to_string()));
                            debug!(
                                origin = %inner.origin(),
                                attempt = retry_attempt,
                                status = response.status,
                                error_code = first_error.map(|err| err.code),
                                error_message = error_message.as_deref(),
                                delay = ?delay,
                                %methods,
                                "retrying RPC read"
                            );
                        }
                        Err(error) => {
                            let error = RpcError::truncate_msg(error.to_string());
                            debug!(
                                origin = %inner.origin(),
                                attempt = retry_attempt,
                                error = %error,
                                delay = ?delay,
                                %methods,
                                "retrying RPC read"
                            );
                        }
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
    use metrics_util::debugging::{DebugValue, DebuggingRecorder};
    use serde_json::value::to_raw_value;
    use tokio::{io::AsyncWriteExt, net::TcpListener};
    use tracing::instrument::WithSubscriber;
    use url::Url;

    use super::*;
    use crate::{
        L1Client, L2Client, RollupClient, RollupProvider, RpcClientConfig, RpcClientKind,
        test_utils::{
            MockResponder, SpanCapture, http_response, json_rpc_error_body, json_rpc_result_body,
            read_http_request_body, spawn_http_sequence,
        },
    };

    fn fast_retry(max_attempts: u32) -> RetryConfig {
        RetryConfig::new(max_attempts, Duration::from_millis(1), Duration::from_millis(10))
    }

    fn retrying_provider(addr: SocketAddr, retry_config: RetryConfig) -> RootProvider<Ethereum> {
        let url = Url::parse(&format!("http://{addr}")).expect("valid url");
        let client = RpcClientConfig::new(url)
            .with_timeout(Duration::from_secs(2))
            .with_retry_config(retry_config)
            .build_retrying_client(RpcClientKind::L1)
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
            let payload = ErrorPayload { code, message: message.into(), data: None };
            assert_eq!(
                RetryingTransport::should_retry_payload(&payload),
                expected,
                "code={code}, message={message:?}"
            );
        }
    }

    #[test]
    fn classifies_http_response_packets() {
        let packet_503_json_rpc =
            ResponsePacket::Single(error_response(1, -32000, "upstream unavailable"));
        assert!(RetryingTransport::should_retry_response(&packet_503_json_rpc, 503));

        let packet_500_revert = ResponsePacket::Single(error_response(1, 3, "execution reverted"));
        assert!(!RetryingTransport::should_retry_response(&packet_500_revert, 500));

        for (code, message) in [
            (-32700, "parse error"),
            (-32600, "invalid request"),
            (-32601, "method not found"),
            (-32602, "invalid params"),
        ] {
            let packet_500_protocol = ResponsePacket::Single(error_response(1, code, message));
            assert!(
                !RetryingTransport::should_retry_response(&packet_500_protocol, 500),
                "500 with JSON-RPC {code} ({message}) must not retry"
            );
        }

        let packet_503_internal =
            ResponsePacket::Single(error_response(1, -32603, "internal error"));
        assert!(RetryingTransport::should_retry_response(&packet_503_internal, 503));

        let packet_400_non_retryable =
            ResponsePacket::Single(error_response(1, -32000, "filter not found"));
        assert!(!RetryingTransport::should_retry_response(&packet_400_non_retryable, 400));

        let batch_with_rate_limit = ResponsePacket::Batch(vec![
            ok_response(1, "0x1"),
            error_response(2, -32005, "rate limit exceeded"),
        ]);
        assert!(!RetryingTransport::should_retry_response(&batch_with_rate_limit, 200));
        assert!(RetryingTransport::should_retry_response(&batch_with_rate_limit, 503));

        let batch_with_revert = ResponsePacket::Batch(vec![
            error_response(1, 3, "execution reverted"),
            error_response(2, -32005, "rate limit exceeded"),
        ]);
        assert!(!RetryingTransport::should_retry_response(&batch_with_revert, 503));
    }

    #[test]
    fn rejects_non_retryable_transport_errors() {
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
                "500 method not found",
                Box::new(|body| {
                    let err = json_rpc_error_body(&body, -32601, "method not found");
                    http_response(
                        "500 Internal Server Error",
                        "content-type: application/json\r\n",
                        &err,
                    )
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
    async fn batch_preserves_http_200_item_errors_and_retries_non_2xx() {
        let (addr, calls, server) = spawn_http_sequence(vec![
            Box::new(|_| http_response("503 Service Unavailable", "", "")),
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
        ])
        .await;

        let url = Url::parse(&format!("http://{addr}")).expect("valid url");
        let client = RpcClientConfig::new(url)
            .with_timeout(Duration::from_secs(2))
            .with_retry_config(fast_retry(2))
            .build_retrying_client(RpcClientKind::L1)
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
        let err = block_call.await.expect_err("second item error should be preserved");
        assert_eq!(err.as_error_resp().map(|e| e.code), Some(-32005));
        assert_eq!(
            calls.load(Ordering::SeqCst),
            2,
            "must retry 503 then not replay HTTP 200 batch"
        );
        server.await.expect("server task");
    }

    #[test]
    fn computes_retry_delay_with_retry_after_and_max_delay_bound() {
        let max_delay = Duration::from_secs(10);
        assert_eq!(
            RetryingTransport::compute_retry_delay(
                Duration::from_millis(100),
                None,
                max_delay,
                u64::MAX,
            ),
            Duration::from_millis(100)
        );
        assert_eq!(
            RetryingTransport::compute_retry_delay(
                Duration::from_secs(2),
                Some(Duration::from_secs(1)),
                max_delay,
                u64::MAX,
            ),
            Duration::from_secs(2)
        );
        assert_eq!(
            RetryingTransport::compute_retry_delay(
                Duration::from_millis(100),
                Some(Duration::from_secs(3)),
                max_delay,
                0,
            ),
            Duration::from_secs(3)
        );
        let jittered_hint = RetryingTransport::compute_retry_delay(
            Duration::from_millis(100),
            Some(Duration::from_secs(4)),
            max_delay,
            500_000_000,
        );
        assert_eq!(jittered_hint, Duration::from_millis(4_500));
        let max_jittered_hint = RetryingTransport::compute_retry_delay(
            Duration::from_millis(100),
            Some(Duration::from_secs(4)),
            max_delay,
            1_000_000_000,
        );
        assert_eq!(max_jittered_hint, Duration::from_secs(5));
        assert_eq!(
            RetryingTransport::compute_retry_delay(
                Duration::from_millis(100),
                Some(Duration::from_secs(60)),
                max_delay,
                0,
            ),
            max_delay
        );
        let clamped_with_jitter = RetryingTransport::compute_retry_delay(
            Duration::from_millis(100),
            Some(Duration::from_secs(60)),
            max_delay,
            1_250_000_000,
        );
        assert!(
            clamped_with_jitter > max_delay && clamped_with_jitter <= Duration::from_millis(12_500),
            "clamped Retry-After should include bounded positive jitter, got {clamped_with_jitter:?}"
        );
        assert_eq!(
            RetryingTransport::compute_retry_delay(Duration::from_secs(13), None, max_delay, 0),
            Duration::from_secs(13),
            "jittered backoff above max_delay must not be collapsed to constant max_delay"
        );
        assert_eq!(
            RetryingTransport::compute_retry_delay(
                Duration::from_secs(13),
                Some(Duration::from_secs(60)),
                max_delay,
                u64::MAX,
            ),
            Duration::from_secs(13),
            "clamped Retry-After must not shorten jittered backoff"
        );
        assert_eq!(
            RetryingTransport::compute_retry_delay(
                Duration::ZERO,
                Some(Duration::MAX),
                Duration::MAX,
                u64::MAX,
            ),
            Duration::MAX,
            "extreme Retry-After durations must not overflow"
        );
    }

    #[tokio::test]
    async fn respects_retry_after_bounded_by_max_delay_for_empty_and_json_rpc_429() {
        let max_delay = Duration::from_millis(50);
        for (label, first_response) in [
            (
                "empty 429 body",
                Box::new(|_: Vec<u8>| {
                    http_response("429 Too Many Requests", "retry-after: 60\r\n", "")
                }) as MockResponder,
            ),
            (
                "json-rpc 429 body",
                Box::new(|body: Vec<u8>| {
                    let err = json_rpc_error_body(&body, -32005, "rate limit exceeded");
                    http_response(
                        "429 Too Many Requests",
                        "retry-after: 60\r\ncontent-type: application/json\r\n",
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
                elapsed >= max_delay && elapsed < Duration::from_secs(10),
                "{label}: expected elapsed in [{max_delay:?}, 10s), got {elapsed:?}"
            );
            server.await.expect("server task");
        }
    }

    #[tokio::test]
    async fn retry_debug_log_truncates_oversized_json_rpc_error_message() {
        let _multi_dispatch_guard =
            tracing::Dispatch::new(tracing::subscriber::NoSubscriber::default());
        let (capture, records) = SpanCapture::new();
        let oversized = "x".repeat(RpcError::MAX_ERROR_MSG_LEN * 3);

        let (addr, calls, server) = spawn_http_sequence(vec![
            Box::new(move |body| {
                let err = json_rpc_error_body(&body, -32000, &oversized);
                http_response("503 Service Unavailable", "content-type: application/json\r\n", &err)
            }),
            Box::new(|body| {
                let ok = json_rpc_result_body(&body, "0x2105");
                http_response("200 OK", "content-type: application/json\r\n", &ok)
            }),
        ])
        .await;

        let url = Url::parse(&format!("http://user:pass@{addr}/v2/secret-key?token=abc"))
            .expect("valid url");
        let client = RpcClientConfig::new(url)
            .with_timeout(Duration::from_secs(2))
            .with_retry_config(fast_retry(1))
            .build_retrying_client(RpcClientKind::L1)
            .expect("build retrying client");
        let provider = RootProvider::<Ethereum>::new(client);
        let chain_id = provider
            .get_chain_id()
            .with_subscriber(capture)
            .await
            .expect("should recover after retry");
        assert_eq!(chain_id, 0x2105);
        assert_eq!(calls.load(Ordering::SeqCst), 2);
        server.await.expect("server task");

        let retry_events: Vec<String> = records
            .lock()
            .expect("lock spans")
            .iter()
            .filter(|line| line.contains("retrying RPC read"))
            .cloned()
            .collect();
        assert_eq!(retry_events.len(), 1, "expected one retry event: {retry_events:?}");
        assert!(
            retry_events[0].contains("... (truncated)"),
            "expected truncated error_message in retry log: {}",
            retry_events[0]
        );
        assert!(
            retry_events[0].len() < RpcError::MAX_ERROR_MSG_LEN + 250,
            "retry event was not bounded: len={}",
            retry_events[0].len()
        );
        assert!(
            retry_events[0].contains(&format!("origin=http://{addr}")),
            "expected origin in retry log: {}",
            retry_events[0]
        );
        assert!(
            retry_events[0].contains("attempt=1"),
            "expected attempt in retry log: {}",
            retry_events[0]
        );
        for secret in ["user", "pass", "secret-key", "token=abc"] {
            assert!(
                !retry_events[0].contains(secret),
                "leaked {secret} in retry log: {}",
                retry_events[0]
            );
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
            .build_retrying_client(RpcClientKind::L1)
            .expect("build retrying client");
        let provider = RootProvider::<Ethereum>::new(client);

        let chain_id = provider.get_chain_id().await.expect("retry after timeout should succeed");
        assert_eq!(chain_id, 0x2105);
        assert_eq!(calls.load(Ordering::SeqCst), 2);
        let _ = done_tx.send(());
        server.await.expect("server task");
    }

    #[tokio::test]
    async fn never_retries_transaction_submission_methods_and_logs_warning() {
        let _multi_dispatch_guard =
            tracing::Dispatch::new(tracing::subscriber::NoSubscriber::default());
        let (capture, records) = SpanCapture::new();
        let single_methods = [
            "eth_sendRawTransaction",
            "eth_sendRawTransactionSync",
            "eth_sendPrivateRawTransaction",
            "mev_sendBundle",
        ];
        let responders: Vec<MockResponder> = (0..=single_methods.len())
            .map(|_| {
                Box::new(|_| http_response("503 Service Unavailable", "", "")) as MockResponder
            })
            .collect();
        let (addr, calls, server) = spawn_http_sequence(responders).await;

        let url = Url::parse(&format!("http://user:pass@{addr}/v2/secret-key?token=abc"))
            .expect("valid url");
        let client = RpcClientConfig::new(url)
            .with_timeout(Duration::from_secs(2))
            .with_retry_config(fast_retry(3))
            .build_retrying_client(RpcClientKind::L1)
            .expect("build retrying client");
        let provider = RootProvider::<Ethereum>::new(client.clone());

        async {
            for (idx, method) in single_methods.iter().enumerate() {
                let _ = provider
                    .raw_request::<_, serde_json::Value>((*method).into(), ("0x00",))
                    .await
                    .expect_err("transaction submission method must not be retried");
                assert_eq!(calls.load(Ordering::SeqCst), idx + 1, "{method} must not be retried");
            }

            let mut batch = client.new_batch();
            let chain_id =
                batch.add_call::<_, alloy_primitives::U64>("eth_chainId", &()).expect("add read");
            let block_number = batch
                .add_call::<_, alloy_primitives::U64>("eth_blockNumber", &())
                .expect("add read 2");
            let gas_price =
                batch.add_call::<_, alloy_primitives::U64>("eth_gasPrice", &()).expect("add read");
            let tx = batch
                .add_call::<_, serde_json::Value>("eth_sendTransaction", &serde_json::json!([{}]))
                .expect("add write");
            let _ =
                batch.send().await.expect_err("batch containing write method must not be retried");
            drop((chain_id, block_number, gas_price, tx));
        }
        .with_subscriber(capture)
        .await;

        assert_eq!(calls.load(Ordering::SeqCst), single_methods.len() + 1);
        server.await.expect("server task");

        let warn_events: Vec<String> = records
            .lock()
            .expect("lock spans")
            .iter()
            .filter(|line| line.contains("non-idempotent RPC method"))
            .cloned()
            .collect();
        assert_eq!(
            warn_events.len(),
            single_methods.len() + 1,
            "expected warning per write request"
        );
        let expected_methods = [
            "eth_sendRawTransaction",
            "eth_sendRawTransactionSync",
            "eth_sendPrivateRawTransaction",
            "mev_sendBundle",
            "eth_sendTransaction",
        ];
        for (event, expected_method) in warn_events.iter().zip(expected_methods) {
            assert!(
                event.contains(&format!("origin=http://{addr}")),
                "expected origin in warning: {event}"
            );
            assert!(
                event.contains(&format!("methods={expected_method}")),
                "expected offending method {expected_method} in warning: {event}"
            );
            for secret in ["user", "pass", "secret-key", "token=abc"] {
                assert!(!event.contains(secret), "leaked {secret} in warning: {event}");
            }
        }
    }

    #[tokio::test]
    async fn emits_retry_counter_by_reason_when_metrics_prefix_is_set() {
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind loopback");
        let addr = listener.local_addr().expect("local addr");
        let server = tokio::spawn(async move {
            // Attempt 1: abrupt EOF -> transport retry
            let (stream, _) = listener.accept().await.expect("accept 1");
            drop(stream);

            // Attempt 2: HTTP 503 with JSON-RPC error body -> http_status retry
            let (mut stream, _) = listener.accept().await.expect("accept 2");
            let body = read_http_request_body(&mut stream).await;
            let err = json_rpc_error_body(&body, -32000, "upstream unavailable");
            let resp = http_response(
                "503 Service Unavailable",
                "content-type: application/json\r\n",
                &err,
            );
            stream.write_all(&resp).await.expect("write 503");
            let _ = stream.shutdown().await;

            // Attempt 3: HTTP 200 with rate-limit JSON-RPC error -> json_rpc retry
            let (mut stream, _) = listener.accept().await.expect("accept 3");
            let body = read_http_request_body(&mut stream).await;
            let err = json_rpc_error_body(&body, -32005, "rate limit exceeded");
            let resp = http_response("200 OK", "content-type: application/json\r\n", &err);
            stream.write_all(&resp).await.expect("write -32005");
            let _ = stream.shutdown().await;

            // Attempt 4: HTTP 200 success
            let (mut stream, _) = listener.accept().await.expect("accept 4");
            let body = read_http_request_body(&mut stream).await;
            let ok = json_rpc_result_body(&body, "0x2105");
            let resp = http_response("200 OK", "content-type: application/json\r\n", &ok);
            stream.write_all(&resp).await.expect("write ok");
            let _ = stream.shutdown().await;
        });

        let recorder = DebuggingRecorder::new();
        let _guard = metrics::set_default_local_recorder(&recorder);

        let url = Url::parse(&format!("http://{addr}")).expect("valid url");
        let client = RpcClientConfig::new(url)
            .with_timeout(Duration::from_secs(2))
            .with_retry_config(fast_retry(4))
            .with_metrics_prefix("base_proposer")
            .build_retrying_client(RpcClientKind::L1)
            .expect("build retrying client");
        let provider = RootProvider::<Ethereum>::new(client);

        let chain_id = provider.get_chain_id().await.expect("should recover after retries");
        assert_eq!(chain_id, 0x2105);
        server.await.expect("server task");

        let snapshot = recorder.snapshotter().snapshot().into_vec();
        for reason in ["transport", "http_status", "json_rpc"] {
            assert!(
                snapshot.iter().any(|(key, _, _, value)| {
                    key.key().name() == "base_proposer_rpc_retries_total"
                        && key
                            .key()
                            .labels()
                            .any(|label| label.key() == "client" && label.value() == "l1")
                        && key
                            .key()
                            .labels()
                            .any(|label| label.key() == "reason" && label.value() == reason)
                        && *value == DebugValue::Counter(1)
                }),
                "expected base_proposer_rpc_retries_total{{client=\"l1\",reason=\"{reason}\"}} == 1, got: {snapshot:?}"
            );
        }
    }

    #[tokio::test]
    async fn clients_emit_distinct_retry_client_labels_with_shared_metrics_prefix() {
        let responders: Vec<MockResponder> = (0..6)
            .map(|_| {
                Box::new(|_| http_response("503 Service Unavailable", "", "")) as MockResponder
            })
            .collect();
        let (addr, calls, server) = spawn_http_sequence(responders).await;

        let recorder = DebuggingRecorder::new();
        let _guard = metrics::set_default_local_recorder(&recorder);

        let url = Url::parse(&format!("http://{addr}")).expect("valid url");
        let base_config = RpcClientConfig::new(url)
            .with_timeout(Duration::from_secs(2))
            .with_retry_config(fast_retry(1))
            .with_metrics_prefix("base_proposer");

        let l1 = L1Client::new(base_config.clone()).expect("build l1 client");
        let l2 = L2Client::new(base_config.clone()).expect("build l2 client");
        let rollup = RollupClient::new(base_config).expect("build rollup client");

        let _ = l1.provider().get_chain_id().await.expect_err("l1 should fail after retry");
        let _ = l2.provider().get_chain_id().await.expect_err("l2 should fail after retry");
        let _ = rollup.sync_status().await.expect_err("rollup should fail after retry");

        assert_eq!(calls.load(Ordering::SeqCst), 6);
        server.await.expect("server task");

        let snapshot = recorder.snapshotter().snapshot().into_vec();
        for client in ["l1", "l2", "rollup"] {
            assert!(
                snapshot.iter().any(|(key, _, _, value)| {
                    key.key().name() == "base_proposer_rpc_retries_total"
                        && key
                            .key()
                            .labels()
                            .any(|label| label.key() == "client" && label.value() == client)
                        && key
                            .key()
                            .labels()
                            .any(|label| label.key() == "reason" && label.value() == "http_status")
                        && *value == DebugValue::Counter(1)
                }),
                "expected base_proposer_rpc_retries_total{{client=\"{client}\",reason=\"http_status\"}} == 1, got: {snapshot:?}"
            );
        }
    }
}
