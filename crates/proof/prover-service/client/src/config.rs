//! Client configuration for connecting to the prover service.

use std::{fmt, time::Duration};

use base_prover_service_protocol::RpcBodyLimits;
use base_retry::RetryConfig;
use jsonrpsee::{
    core::client::Error as JsonRpcClientError,
    http_client::{HttpClient, HttpClientBuilder},
};
use thiserror::Error;
use tracing::debug;
use url::Url;

/// Errors that can occur during prover-service client configuration validation.
#[derive(Clone, Debug, Error, Eq, PartialEq)]
pub enum ProverServiceClientConfigError {
    /// The configured endpoint URL cannot be parsed.
    #[error("endpoint URL is invalid: {0}")]
    InvalidEndpointUrl(String),
    /// The configured endpoint URL uses an unsupported scheme.
    #[error("endpoint URL scheme must be http or https")]
    InvalidEndpointScheme,
    /// The configured endpoint URL does not include a host.
    #[error("endpoint URL must include a host")]
    MissingEndpointHost,
    /// The configured request timeout is zero.
    #[error("request timeout must be greater than zero")]
    ZeroRequestTimeout,
    /// The configured maximum request body size is zero.
    #[error("max request body size must be greater than zero")]
    ZeroMaxRequestBodyBytes,
    /// The configured maximum response body size is zero.
    #[error("max response body size must be greater than zero")]
    ZeroMaxResponseBodyBytes,
    /// The configured retry initial delay is greater than the retry max delay.
    #[error("retry initial delay must be less than or equal to retry max delay")]
    RetryInitialDelayExceedsMaxDelay,
    /// The configured retry policy is unbounded.
    #[error("unbounded retries are not allowed for prover-service clients")]
    UnboundedRetryNotAllowed,
}

/// Errors that can occur when building a prover-service client.
#[derive(Debug, Error)]
pub enum ProverServiceClientBuildError {
    /// The client configuration is invalid.
    #[error("invalid prover-service client config: {0}")]
    InvalidConfig(#[from] ProverServiceClientConfigError),
    /// A JSON-RPC client, server, or transport error occurred.
    #[error("prover-service RPC/transport failure: {0}")]
    RpcTransport(#[from] JsonRpcClientError),
}

/// Configuration shared by prover-service client roles.
#[derive(Clone, Eq, PartialEq)]
pub struct ProverServiceClientConfig {
    endpoint: String,
    request_timeout: Duration,
    retry: RetryConfig,
    max_request_body_bytes: u32,
    max_response_body_bytes: u32,
}

impl fmt::Debug for ProverServiceClientConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let endpoint = Url::parse(&self.endpoint)
            .map(|url| url.origin().ascii_serialization())
            .unwrap_or_else(|_| "<invalid>".to_string());
        f.debug_struct("ProverServiceClientConfig")
            .field("endpoint", &endpoint)
            .field("request_timeout", &self.request_timeout)
            .field("retry", &self.retry)
            .field("max_request_body_bytes", &self.max_request_body_bytes)
            .field("max_response_body_bytes", &self.max_response_body_bytes)
            .finish()
    }
}

impl ProverServiceClientConfig {
    /// Default per-request timeout for prover-service JSON-RPC calls.
    pub const DEFAULT_REQUEST_TIMEOUT: Duration = Duration::from_secs(60);

    /// Create a client configuration for the given HTTP endpoint.
    pub fn new(endpoint: impl Into<String>) -> Self {
        Self {
            endpoint: endpoint.into(),
            request_timeout: Self::DEFAULT_REQUEST_TIMEOUT,
            retry: RetryConfig::default(),
            max_request_body_bytes: RpcBodyLimits::DEFAULT_PROOF_MAX_BODY_BYTES,
            max_response_body_bytes: RpcBodyLimits::DEFAULT_PROOF_MAX_BODY_BYTES,
        }
    }

    /// Return the prover-service HTTP endpoint.
    pub fn endpoint(&self) -> &str {
        &self.endpoint
    }

    /// Return the configured per-request timeout.
    pub const fn request_timeout(&self) -> Duration {
        self.request_timeout
    }

    /// Return the retry configuration applied by [`crate::ProofRequesterClient`] and
    /// idempotent [`crate::ProverWorkerClient`] JSON-RPC methods.
    pub const fn retry_config(&self) -> RetryConfig {
        self.retry
    }

    /// Return the configured maximum JSON-RPC request body size in bytes.
    pub const fn max_request_body_bytes(&self) -> u32 {
        self.max_request_body_bytes
    }

    /// Return the configured maximum JSON-RPC response body size in bytes.
    pub const fn max_response_body_bytes(&self) -> u32 {
        self.max_response_body_bytes
    }

    /// Set the per-request timeout used by the JSON-RPC HTTP client.
    pub const fn with_request_timeout(mut self, request_timeout: Duration) -> Self {
        self.request_timeout = request_timeout;
        self
    }

    /// Set the retry configuration applied by [`crate::ProofRequesterClient`] and
    /// idempotent [`crate::ProverWorkerClient`] JSON-RPC methods.
    pub const fn with_retry_config(mut self, retry: RetryConfig) -> Self {
        self.retry = retry;
        self
    }

    /// Set the maximum JSON-RPC request body size in bytes.
    pub const fn with_max_request_body_bytes(mut self, max_request_body_bytes: u32) -> Self {
        self.max_request_body_bytes = max_request_body_bytes;
        self
    }

    /// Set the maximum JSON-RPC response body size in bytes.
    pub const fn with_max_response_body_bytes(mut self, max_response_body_bytes: u32) -> Self {
        self.max_response_body_bytes = max_response_body_bytes;
        self
    }

    /// Validate the endpoint, timeout, body size, and retry fields.
    pub fn validate(&self) -> Result<(), ProverServiceClientConfigError> {
        let endpoint = Url::parse(&self.endpoint)
            .map_err(|err| ProverServiceClientConfigError::InvalidEndpointUrl(err.to_string()))?;

        if !matches!(endpoint.scheme(), "http" | "https") {
            return Err(ProverServiceClientConfigError::InvalidEndpointScheme);
        }

        if endpoint.host().is_none() {
            return Err(ProverServiceClientConfigError::MissingEndpointHost);
        }

        if self.request_timeout.is_zero() {
            return Err(ProverServiceClientConfigError::ZeroRequestTimeout);
        }

        if self.max_request_body_bytes == 0 {
            return Err(ProverServiceClientConfigError::ZeroMaxRequestBodyBytes);
        }

        if self.max_response_body_bytes == 0 {
            return Err(ProverServiceClientConfigError::ZeroMaxResponseBodyBytes);
        }

        // `max_attempts == 0` disables retries; `None` is not allowed for this RPC client.
        if self.retry.max_attempts.is_none() {
            return Err(ProverServiceClientConfigError::UnboundedRetryNotAllowed);
        }

        if self.retry.initial_delay > self.retry.max_delay {
            return Err(ProverServiceClientConfigError::RetryInitialDelayExceedsMaxDelay);
        }

        Ok(())
    }

    /// Build a JSON-RPC HTTP client from this configuration.
    pub fn build_http_client(&self) -> Result<HttpClient, ProverServiceClientBuildError> {
        self.validate()?;

        let builder = HttpClientBuilder::default()
            .request_timeout(self.request_timeout)
            .max_request_size(self.max_request_body_bytes)
            .max_response_size(self.max_response_body_bytes);

        debug!("building prover-service client");
        builder.build(&self.endpoint).map_err(ProverServiceClientBuildError::from)
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use jsonrpsee::{
        RpcModule,
        core::{client::ClientT, http_helpers::HttpError},
        http_client::transport::Error as HttpTransportError,
        rpc_params,
        server::{Server, ServerConfig as JsonRpcServerConfig},
    };
    use rstest::rstest;

    use super::*;
    use crate::ProverServiceClientError;

    #[test]
    fn config_validation_accepts_valid_config() {
        let config = ProverServiceClientConfig::new("http://localhost:8545")
            .with_request_timeout(Duration::from_secs(1));

        config.validate().expect("valid config should pass validation");
    }

    #[test]
    fn config_debug_redacts_endpoint_secrets() {
        let config = ProverServiceClientConfig::new(
            "https://user:password@prover.example/rpc/api-key?token=secret",
        );
        let debug = format!("{config:?}");

        assert!(debug.contains("https://prover.example"));
        for secret in ["user", "password", "api-key", "token=secret"] {
            assert!(!debug.contains(secret));
        }
    }

    #[rstest]
    #[case::url_without_host("http://", Duration::from_secs(1), "host")]
    #[case::non_http_url_scheme(
        "file:///tmp/prover-service.sock",
        Duration::from_secs(1),
        "scheme"
    )]
    #[case::zero_request_timeout("http://localhost:8545", Duration::ZERO, "request timeout")]
    fn config_validation_rejects_invalid_config(
        #[case] endpoint: &str,
        #[case] request_timeout: Duration,
        #[case] expected_message: &str,
    ) {
        let config = ProverServiceClientConfig::new(endpoint).with_request_timeout(request_timeout);

        let err = config.validate().expect_err("invalid config should fail validation");

        assert!(err.to_string().contains(expected_message));
    }

    #[test]
    fn config_validation_rejects_retry_initial_delay_greater_than_max_delay() {
        let config = ProverServiceClientConfig::new("http://localhost:8545").with_retry_config(
            RetryConfig::new(3, Duration::from_secs(60), Duration::from_millis(50)),
        );

        let err = config.validate().expect_err("invalid retry config should fail validation");

        assert_eq!(err, ProverServiceClientConfigError::RetryInitialDelayExceedsMaxDelay);
    }

    #[test]
    fn config_validation_accepts_zero_retry_max_attempts() {
        // `max_attempts == 0` disables retries; validation must not reject it.
        let config = ProverServiceClientConfig::new("http://localhost:8545").with_retry_config(
            RetryConfig::new(0, Duration::from_millis(10), Duration::from_millis(20)),
        );

        config.validate().expect("zero max_attempts retry config should pass validation");
    }

    #[test]
    fn config_validation_rejects_unbounded_retry() {
        let config = ProverServiceClientConfig::new("http://localhost:8545").with_retry_config(
            RetryConfig::unbounded(Duration::from_millis(10), Duration::from_millis(20)),
        );

        let err = config.validate().expect_err("unbounded retry config should fail validation");

        assert_eq!(err, ProverServiceClientConfigError::UnboundedRetryNotAllowed);
    }

    #[test]
    fn config_defaults_body_limits_to_thirty_two_mib() {
        let config = ProverServiceClientConfig::new("http://localhost:8545");
        assert_eq!(config.max_request_body_bytes(), 32 * 1024 * 1024);
        assert_eq!(config.max_response_body_bytes(), 32 * 1024 * 1024);
    }

    #[test]
    fn config_validation_rejects_zero_body_limits() {
        let zero_req =
            ProverServiceClientConfig::new("http://localhost:8545").with_max_request_body_bytes(0);
        assert_eq!(
            zero_req.validate(),
            Err(ProverServiceClientConfigError::ZeroMaxRequestBodyBytes)
        );

        let zero_resp =
            ProverServiceClientConfig::new("http://localhost:8545").with_max_response_body_bytes(0);
        assert_eq!(
            zero_resp.validate(),
            Err(ProverServiceClientConfigError::ZeroMaxResponseBodyBytes)
        );
    }

    #[tokio::test]
    async fn client_round_trips_payloads_above_ten_mib_and_enforces_configured_limits() {
        let mut module = RpcModule::new(());
        module
            .register_method("test_echo", |params, _, _| params.one::<String>())
            .expect("test_echo method should register");

        let server_cfg = JsonRpcServerConfig::builder()
            .max_request_body_size(32 * 1024 * 1024)
            .max_response_body_size(32 * 1024 * 1024)
            .build();
        let server = Server::builder()
            .set_config(server_cfg)
            .build("127.0.0.1:0")
            .await
            .expect("server should bind");
        let endpoint = format!("http://{}", server.local_addr().expect("local addr"));
        let handle = server.start(module);

        // 11 MiB exceeds jsonrpsee's 10 MiB client default in both directions.
        let large_payload = "a".repeat(11 * 1024 * 1024);
        let default_client = ProverServiceClientConfig::new(endpoint.clone())
            .build_http_client()
            .expect("default client should build");
        let echoed: String = default_client
            .request("test_echo", rpc_params![large_payload.clone()])
            .await
            .expect("default 32 MiB client should round-trip 11 MiB payload");
        assert_eq!(echoed.len(), large_payload.len());

        let small_req_client = ProverServiceClientConfig::new(endpoint.clone())
            .with_max_request_body_bytes(256)
            .build_http_client()
            .expect("small-request client should build");
        let req_err = small_req_client
            .request::<String, _>("test_echo", rpc_params!["b".repeat(512)])
            .await
            .expect_err("oversized request should be rejected by client");
        assert!(
            matches!(
                &req_err,
                JsonRpcClientError::Transport(err)
                    if matches!(
                        err.downcast_ref::<HttpTransportError>(),
                        Some(HttpTransportError::RequestTooLarge)
                    )
            ),
            "unexpected request limit error: {req_err}"
        );
        assert!(
            !ProverServiceClientError::from(req_err).is_retryable(),
            "client request-size rejection should not be retried"
        );

        let small_resp_client = ProverServiceClientConfig::new(endpoint)
            .with_max_response_body_bytes(256)
            .build_http_client()
            .expect("small-response client should build");
        let resp_err = small_resp_client
            .request::<String, _>("test_echo", rpc_params!["c".repeat(512)])
            .await
            .expect_err("oversized response should be rejected by client");
        assert!(
            matches!(
                &resp_err,
                JsonRpcClientError::Transport(err)
                    if matches!(
                        err.downcast_ref::<HttpTransportError>(),
                        Some(HttpTransportError::Http(HttpError::TooLarge))
                    )
            ),
            "unexpected response limit error: {resp_err}"
        );
        assert!(
            !ProverServiceClientError::from(resp_err).is_retryable(),
            "client response-size rejection should not be retried"
        );

        // Server-side 413 Payload Too Large should also be classified as non-retryable.
        let small_req_server = Server::builder()
            .set_config(JsonRpcServerConfig::builder().max_request_body_size(256).build())
            .build("127.0.0.1:0")
            .await
            .expect("small-request server should bind");
        let small_req_endpoint =
            format!("http://{}", small_req_server.local_addr().expect("local addr"));
        let small_req_handle = small_req_server.start(RpcModule::new(()));
        let server_413_err = ProverServiceClientConfig::new(small_req_endpoint)
            .build_http_client()
            .expect("default client should build")
            .request::<String, _>("test_echo", rpc_params!["d".repeat(512)])
            .await
            .expect_err("server should reject oversized request with HTTP 413");
        assert!(
            matches!(
                &server_413_err,
                JsonRpcClientError::Transport(err)
                    if matches!(
                        err.downcast_ref::<HttpTransportError>(),
                        Some(HttpTransportError::Rejected { status_code: 413 })
                    )
            ),
            "unexpected server 413 error: {server_413_err}"
        );
        assert!(
            !ProverServiceClientError::from(server_413_err).is_retryable(),
            "server HTTP 413 rejection should not be retried"
        );
        small_req_handle.stop().expect("small-request server should stop");
        small_req_handle.stopped().await;

        handle.stop().expect("server should stop");
        handle.stopped().await;
    }
}
