//! Configuration constants for proof RPC clients.

use std::time::Duration;

use alloy_rpc_client::RpcClient;
use alloy_transport_http::{Http, reqwest::Client};
use backon::Retryable;
use base_retry::RetryConfig;
use url::Url;

use crate::{RpcError, RpcResult};

/// Default LRU cache size for RPC responses.
pub const DEFAULT_CACHE_SIZE: usize = 1000;

/// Configuration for the RPC client.
#[derive(Debug, Clone)]
pub struct RpcClientConfig {
    /// RPC endpoint URL.
    pub endpoint: Url,
    /// Request timeout.
    pub timeout: Duration,
    /// Cache size for RPC responses.
    pub cache_size: usize,
    /// Retry configuration.
    pub retry_config: RetryConfig,
    /// Skip TLS certificate verification.
    pub skip_tls_verify: bool,
    /// Optional Prometheus metrics prefix for cache counters.
    pub metrics_prefix: Option<String>,
}

impl RpcClientConfig {
    /// Creates a new RPC client configuration with defaults.
    pub fn new(endpoint: Url) -> Self {
        Self {
            endpoint,
            timeout: Duration::from_secs(30),
            cache_size: DEFAULT_CACHE_SIZE,
            retry_config: RetryConfig::default(),
            skip_tls_verify: false,
            metrics_prefix: None,
        }
    }

    /// Sets the request timeout.
    pub const fn with_timeout(mut self, timeout: Duration) -> Self {
        self.timeout = timeout;
        self
    }

    /// Sets the cache size.
    pub const fn with_cache_size(mut self, cache_size: usize) -> Self {
        self.cache_size = cache_size;
        self
    }

    /// Sets the retry configuration.
    pub const fn with_retry_config(mut self, retry_config: RetryConfig) -> Self {
        self.retry_config = retry_config;
        self
    }

    /// Sets whether to skip TLS certificate verification.
    pub const fn with_skip_tls_verify(mut self, skip: bool) -> Self {
        self.skip_tls_verify = skip;
        self
    }

    /// Sets the Prometheus metrics prefix for cache counters.
    pub fn with_metrics_prefix(mut self, prefix: impl Into<String>) -> Self {
        self.metrics_prefix = Some(prefix.into());
        self
    }

    /// Builds an HTTP provider configured with the given endpoint, timeout, and TLS settings.
    pub fn build_client(&self) -> RpcResult<RpcClient> {
        let mut builder = Client::builder().timeout(self.timeout);

        if self.skip_tls_verify {
            tracing::warn!("TLS certificate verification is disabled for RPC connection");
            builder = builder.danger_accept_invalid_certs(true);
        }

        let client = builder
            .build()
            .map_err(|e| RpcError::Connection(format!("Failed to build HTTP client: {e}")))?;

        let http = Http::with_client(client, self.endpoint.clone());
        Ok(RpcClient::new(http, false))
    }
}

/// Retry policy for proof RPC reads.
#[derive(Debug, Clone, Copy)]
pub struct RpcRetry(pub RetryConfig);
impl RpcRetry {
    /// Retry transient failures only, with the same policy for all proof RPC reads.
    pub async fn run<T, F: Future<Output = RpcResult<T>>>(
        &self,
        operation: &'static str,
        call: impl Fn() -> F,
    ) -> RpcResult<T> {
        call.retry(self.0.to_backoff_builder())
            .when(RpcError::is_retryable)
            .notify(|error, delay| tracing::debug!(%error, ?delay, operation, "retrying RPC read"))
            .await
    }
}
