use std::time::Duration;

use jsonrpsee::{
    core::{ClientError, TEN_MB_SIZE_BYTES, middleware::layer::RpcLogger},
    http_client::{HttpClient, HttpClientBuilder, RpcService, transport::HttpBackend},
};

use super::{ZstdRequest, ZstdRequestLayer};
use crate::config::{DEFAULT_MAX_BATCH_SIZE, DEFAULT_MAX_RPS};

/// HTTP client a forwarder sends with.
pub type ForwardingClient = HttpClient<RpcLogger<RpcService<ZstdRequest<HttpBackend>>>>;

/// Internal buffer cap used when RPC batch size is configured as unlimited.
pub(crate) const UNLIMITED_BATCH_BUFFER_LIMIT: usize = 1024;

/// Configuration for transaction forwarders.
///
/// Each forwarder receives from its own queue and forwards transactions via
/// `base_insertValidatedTransactions`.
/// An isolated request is sent immediately, but any other requests already
/// waiting in the queue are drained into the same batch (capped at
/// `max_batch_size`). While the rate limit holds the next send back, incoming
/// transactions buffer and flush as a single batch when it is due.
#[derive(Debug, Clone)]
pub(crate) struct ForwarderConfig {
    /// Average RPC requests per second per forwarder; after an idle second requests go out with
    /// little spacing, which grows as the budget is spent. 0 = unlimited.
    pub(crate) max_rps: u32,
    /// Maximum transactions per RPC request. 0 = unlimited.
    pub(crate) max_batch_size: usize,
    /// Maximum encoded size of one RPC request in bytes, enforced by the HTTP client.
    pub(crate) max_request_size: u32,
    /// Maximum RPC send retries before dropping a batch.
    pub(crate) max_retries: u32,
    /// Base delay between retries (doubles each attempt).
    pub(crate) retry_backoff: Duration,
    /// Per-request timeout for the HTTP client.
    pub(crate) request_timeout: Duration,
    /// Send batches of inserts as one `base_insertValidatedTransactions` call. Always on in
    /// production; tests turn it off to exercise the JSON-RPC batch of single calls.
    pub(crate) batched_insert: bool,
    /// Zstd-compress request bodies. The destination must decode `Content-Encoding: zstd`.
    pub(crate) zstd: bool,
}

impl ForwarderConfig {
    /// Most requests the forwarder sends in one batch.
    ///
    /// An unlimited `max_batch_size` is still capped, so one flush cannot grow without bound.
    pub(crate) const fn batch_limit(&self) -> usize {
        if self.max_batch_size == 0 { UNLIMITED_BATCH_BUFFER_LIMIT } else { self.max_batch_size }
    }

    /// Builds the HTTP client for one destination.
    pub(crate) fn client(&self, url: &url::Url) -> Result<ForwardingClient, ClientError> {
        HttpClientBuilder::default()
            .request_timeout(self.request_timeout)
            .max_request_size(self.max_request_size)
            .set_http_middleware(
                tower::ServiceBuilder::new().layer(ZstdRequestLayer::new(self.zstd)),
            )
            .build(url.as_str())
    }
}

impl Default for ForwarderConfig {
    fn default() -> Self {
        Self {
            max_rps: DEFAULT_MAX_RPS,
            max_batch_size: DEFAULT_MAX_BATCH_SIZE,
            max_request_size: TEN_MB_SIZE_BYTES,
            max_retries: 3,
            retry_backoff: Duration::from_millis(100),
            request_timeout: Duration::from_secs(1),
            batched_insert: true,
            zstd: false,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn defaults() {
        let config = ForwarderConfig::default();
        assert_eq!(config.max_rps, DEFAULT_MAX_RPS);
        assert_eq!(config.max_batch_size, DEFAULT_MAX_BATCH_SIZE);
        assert_eq!(config.max_request_size, TEN_MB_SIZE_BYTES);
        assert_eq!(config.max_retries, 3);
        assert_eq!(config.retry_backoff, Duration::from_millis(100));
        assert_eq!(config.request_timeout, Duration::from_secs(1));
    }

    #[test]
    fn zero_means_unlimited() {
        let config = ForwarderConfig { max_rps: 0, max_batch_size: 0, ..Default::default() };
        assert_eq!(config.max_rps, 0);
        assert_eq!(config.max_batch_size, 0);
    }
}
