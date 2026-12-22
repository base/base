//! Classification of transient RPC transport failures.

use std::time::Duration;

use alloy_transport::{
    TransportError,
    layers::{RateLimitRetryPolicy, RetryPolicy},
};
use alloy_transport_http::reqwest;

/// Retries RPC failures that a later attempt can fix: request timeouts, rate limits, server and
/// proxy 5xx responses other than 501, dropped backends, and connection, timeout, request, or
/// body failures in the HTTP client.
#[derive(Debug, Clone, Copy, Default)]
pub struct TransientRpcRetryPolicy;

impl RetryPolicy for TransientRpcRetryPolicy {
    fn should_retry(&self, error: &TransportError) -> bool {
        let Some(kind) = error.as_transport_err() else {
            return RateLimitRetryPolicy::default().should_retry(error);
        };
        if let Some(http) = kind.as_http_error() {
            // Alloy treats any status >= 400 with Retry-After as retryable.
            return matches!(http.status, 408 | 429)
                || ((500..600).contains(&http.status) && http.status != 501);
        }
        RateLimitRetryPolicy::default().should_retry(error)
            || kind.is_backend_gone()
            || kind.as_custom().and_then(|err| err.downcast_ref::<reqwest::Error>()).is_some_and(
                |err| err.is_timeout() || err.is_connect() || err.is_request() || err.is_body(),
            )
    }

    fn backoff_hint(&self, error: &TransportError) -> Option<Duration> {
        RateLimitRetryPolicy::default().backoff_hint(error)
    }
}

#[cfg(test)]
mod tests {
    use std::net::Ipv4Addr;

    use alloy_json_rpc::ErrorPayload;
    use alloy_transport::TransportErrorKind;
    use rstest::rstest;
    use tokio::net::TcpListener;

    use super::*;

    #[tokio::test]
    async fn dropped_http_connection_is_transient() {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let _ = listener.accept().await;
        });
        let error = reqwest::Client::builder()
            .no_proxy()
            .timeout(Duration::from_secs(2))
            .build()
            .unwrap()
            .get(format!("http://{addr}"))
            .send()
            .await
            .unwrap_err();
        server.await.unwrap();
        assert!(error.is_request() || error.is_body() || error.is_connect(), "{error:?}");
        assert!(TransientRpcRetryPolicy.should_retry(&TransportErrorKind::custom(error)));
    }

    #[rstest]
    #[case(-32005, true)]
    #[case(-32602, false)]
    fn uses_rpc_rate_limit_codes(#[case] code: i64, #[case] retry: bool) {
        let error =
            TransportError::ErrorResp(ErrorPayload { code, message: "error".into(), data: None });
        assert_eq!(TransientRpcRetryPolicy.should_retry(&error), retry);
    }

    #[rstest]
    #[case(TransportErrorKind::backend_gone(), true)]
    #[case(TransportErrorKind::non_retryable_str("invalid request"), false)]
    fn classifies_transport_failures(#[case] error: TransportError, #[case] retry: bool) {
        assert_eq!(TransientRpcRetryPolicy.should_retry(&error), retry);
    }

    #[rstest]
    #[case(400, false)]
    #[case(401, false)]
    #[case(408, true)]
    #[case(429, true)]
    #[case(500, true)]
    #[case(501, false)]
    #[case(502, true)]
    #[case(503, true)]
    #[case(504, true)]
    #[case(520, true)]
    #[case(524, true)]
    #[case(599, true)]
    #[case(600, false)]
    fn http_status_policy(
        #[case] status: u16,
        #[case] retry: bool,
        #[values(None, Some(Duration::from_secs(1)))] retry_after: Option<Duration>,
    ) {
        let error =
            TransportErrorKind::http_error_with_retry_after(status, String::new(), retry_after);
        assert_eq!(TransientRpcRetryPolicy.should_retry(&error), retry);
    }
}
