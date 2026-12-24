//! Shared configuration for proof RPC clients.

use std::time::Duration;

use alloy_rpc_client::RpcClient;
use base_retry::RetryConfig;
use reqwest::Client;
use url::Url;

use crate::{RedactingTransport, RetryingTransport, RpcError, RpcResult};

/// Default LRU cache size for RPC responses.
pub const DEFAULT_CACHE_SIZE: usize = 1000;

/// Read-only proof RPC client kind used to label retry metrics.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RpcClientKind {
    /// Ethereum L1 RPC client.
    L1,
    /// Base L2 execution RPC client.
    L2,
    /// Base rollup node (`op-node`) RPC client.
    Rollup,
}

impl RpcClientKind {
    /// Returns the Prometheus `client` label value for this RPC client kind.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::L1 => "l1",
            Self::L2 => "l2",
            Self::Rollup => "rollup",
        }
    }
}

/// Configuration for the RPC client.
#[derive(Clone, derive_more::Debug)]
pub struct RpcClientConfig {
    /// RPC endpoint URL.
    #[debug("{:?}", endpoint.origin().ascii_serialization())]
    pub endpoint: Url,
    /// Per-attempt HTTP request timeout.
    pub timeout: Duration,
    /// Cache size for RPC responses.
    pub cache_size: usize,
    /// Retry configuration.
    pub retry_config: RetryConfig,
    /// Skip TLS certificate verification.
    pub skip_tls_verify: bool,
    /// Optional Prometheus metrics prefix for cache and retry counters.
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

    /// Sets the per-attempt HTTP request timeout.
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

    /// Sets the Prometheus metrics prefix for cache and retry counters.
    pub fn with_metrics_prefix(mut self, prefix: impl Into<String>) -> Self {
        self.metrics_prefix = Some(prefix.into());
        self
    }

    /// Builds a [`RedactingTransport`] configured with the endpoint, timeout, and TLS settings.
    fn build_transport(&self) -> RpcResult<RedactingTransport> {
        let mut builder = Client::builder().timeout(self.timeout);

        if self.skip_tls_verify {
            tracing::warn!(
                endpoint = %self.endpoint.origin().ascii_serialization(),
                "TLS certificate verification is disabled for RPC connection"
            );
            builder = builder.danger_accept_invalid_certs(true);
        }

        let client = builder
            .build()
            .map_err(|e| RpcError::Connection(format!("Failed to build HTTP client: {e}")))?;

        Ok(RedactingTransport::new(client, self.endpoint.clone()))
    }

    /// Builds an HTTP [`RpcClient`] without transport-level retries.
    ///
    /// Use this for transaction submission providers (such as `SimpleTxManager`) or callers that
    /// manage retries externally.
    pub fn build_client(&self) -> RpcResult<RpcClient> {
        Ok(RpcClient::new(self.build_transport()?, false))
    }

    /// Builds a read-only HTTP [`RpcClient`] configured with the endpoint, per-attempt timeout,
    /// TLS settings, and transport-level retries using [`Self::retry_config`].
    ///
    /// `client` labels `{prefix}_rpc_retries_total` when [`Self::metrics_prefix`] is set. Only use
    /// this for read-only clients; never use it on transaction submission providers.
    pub fn build_retrying_client(&self, client: RpcClientKind) -> RpcResult<RpcClient> {
        let mut transport = RetryingTransport::new(self.build_transport()?, self.retry_config);
        if let Some(prefix) = &self.metrics_prefix {
            transport = transport.with_metrics_prefix(prefix, client.as_str());
        }
        Ok(RpcClient::new(transport, false))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn debug_redacts_endpoint_to_origin() {
        let url = Url::parse("https://user:pass@rpc.example.com:8545/v2/secret-key?token=abc")
            .expect("valid url");
        let debug = format!("{:?}", RpcClientConfig::new(url));
        assert!(debug.contains("https://rpc.example.com:8545"), "missing origin in {debug}");
        for secret in ["user", "pass", "secret-key", "token=abc"] {
            assert!(!debug.contains(secret), "leaked {secret} in {debug}");
        }
    }
}
