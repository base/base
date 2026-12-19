//! L1 RPC client implementation.

use std::time::Duration;

use alloy_eips::BlockNumberOrTag;
use alloy_primitives::{Address, B256, U256};
use alloy_provider::{Provider, RootProvider};
use alloy_rpc_types_eth::{BlockId, Header};
use async_trait::async_trait;
use backon::Retryable;
use base_retry::RetryConfig;
use tracing::debug;
use url::Url;

use super::{
    HttpProvider, RpcClientConfig,
    cache::MeteredCache,
    error::{RpcError, RpcResult},
    traits::L1Provider,
};

/// L1 RPC client implementation using Alloy.
pub struct L1Client {
    /// The underlying HTTP provider.
    provider: HttpProvider,
    /// Cache for headers by hash.
    headers_cache: MeteredCache<B256, Header>,
    /// Retry configuration.
    retry_config: RetryConfig,
}

impl std::fmt::Debug for L1Client {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("L1Client")
            .field("headers_cache_entries", &self.headers_cache.entry_count())
            .finish_non_exhaustive()
    }
}

impl L1Client {
    /// Builds an [`HttpProvider`] with the given endpoint, timeout, and TLS settings, for callers
    /// that need a raw provider without the client's caches or retries.
    pub fn build_provider(
        endpoint: Url,
        timeout: Duration,
        skip_tls_verify: bool,
    ) -> RpcResult<HttpProvider> {
        let client = RpcClientConfig::new(endpoint)
            .with_timeout(timeout)
            .with_skip_tls_verify(skip_tls_verify)
            .build_client()?;
        Ok(RootProvider::new(client))
    }

    /// Creates a new L1 client from the given configuration.
    pub fn new(config: RpcClientConfig) -> RpcResult<Self> {
        let provider = RootProvider::new(config.build_client()?);

        let mut headers_cache = MeteredCache::with_capacity("l1_headers", config.cache_size);
        if let Some(prefix) = &config.metrics_prefix {
            headers_cache = headers_cache.with_metrics_prefix(prefix);
        }

        Ok(Self { provider, headers_cache, retry_config: config.retry_config })
    }

    /// Returns the underlying [`HttpProvider`].
    pub const fn provider(&self) -> &HttpProvider {
        &self.provider
    }

    /// Returns the headers cache.
    pub const fn headers_cache(&self) -> &MeteredCache<B256, Header> {
        &self.headers_cache
    }
}

#[async_trait]
impl L1Provider for L1Client {
    async fn header_by_number(&self, block: BlockNumberOrTag) -> RpcResult<Header> {
        let block_id: BlockId = block.into();

        let block = (|| async { self.provider.get_block(block_id).await.map_err(RpcError::from) })
            .retry(self.retry_config.to_backoff_builder())
            .when(RpcError::is_retryable)
            .notify(|error, delay| {
                debug!(
                    error = %error,
                    delay = ?delay,
                    operation = "L1Client::header_by_number",
                    "retrying RPC read"
                );
            })
            .await?
            .ok_or_else(|| {
                RpcError::HeaderNotFound(format!("Header not found for {block_id:?}"))
            })?;

        let header = block.header;

        // Cache the header by its hash
        self.headers_cache.insert(header.hash, header.clone()).await;

        Ok(header)
    }

    async fn header_by_hash(&self, hash: B256) -> RpcResult<Header> {
        // Check cache first
        if let Some(header) = self.headers_cache.get(&hash).await {
            return Ok(header);
        }

        let block = (|| async {
            self.provider.get_block(BlockId::Hash(hash.into())).await.map_err(RpcError::from)
        })
        .retry(self.retry_config.to_backoff_builder())
        .when(RpcError::is_retryable)
        .notify(|error, delay| {
            debug!(
                error = %error,
                delay = ?delay,
                operation = "L1Client::header_by_hash",
                "retrying RPC read"
            );
        })
        .await?
        .ok_or_else(|| RpcError::HeaderNotFound(format!("Header not found for hash {hash}")))?;

        let header = block.header;

        // Cache the result
        self.headers_cache.insert(hash, header.clone()).await;

        Ok(header)
    }

    async fn get_balance(&self, address: Address) -> RpcResult<U256> {
        (|| async { self.provider.get_balance(address).await.map_err(RpcError::from) })
            .retry(self.retry_config.to_backoff_builder())
            .when(RpcError::is_retryable)
            .notify(|error, delay| {
                debug!(
                    error = %error,
                    delay = ?delay,
                    operation = "L1Client::get_balance",
                    "retrying RPC read"
                );
            })
            .await
    }
}

#[cfg(test)]
mod tests {
    use tokio::net::TcpListener;

    use super::*;

    #[tokio::test(start_paused = true)]
    async fn build_provider_enforces_configured_timeout() {
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind loopback listener");
        let addr = listener.local_addr().expect("local addr");
        let endpoint = Url::parse(&format!("http://user:pass@{addr}/v2/secret-key?token=abc"))
            .expect("valid url");

        let timeout = Duration::from_secs(1);
        let provider =
            L1Client::build_provider(endpoint.clone(), timeout, false).expect("build provider");
        let l1_client = L1Client::new(RpcClientConfig::new(endpoint).with_timeout(timeout))
            .expect("build l1 client");

        let is_timeout = |err: &(dyn std::error::Error + 'static)| {
            let mut current: Option<&(dyn std::error::Error + 'static)> = Some(err);
            while let Some(source) = current {
                if source.downcast_ref::<reqwest::Error>().is_some_and(reqwest::Error::is_timeout) {
                    return true;
                }
                current = source.source();
            }
            false
        };

        let err = tokio::time::timeout(timeout * 2, provider.get_chain_id())
            .await
            .expect("provider should time out instead of hanging")
            .expect_err("stalled endpoint should time out");
        assert!(is_timeout(&err), "expected timeout error, got: {err:?}");
        for secret in ["user", "pass", "secret-key", "token=abc"] {
            assert!(!err.to_string().contains(secret), "leaked {secret}: {err}");
        }

        let shared_err = tokio::time::timeout(timeout * 2, l1_client.provider().get_chain_id())
            .await
            .expect("shared provider should time out instead of hanging")
            .expect_err("shared provider should also enforce timeout");
        assert!(is_timeout(&shared_err), "expected timeout error, got: {shared_err:?}");
        for secret in ["user", "pass", "secret-key", "token=abc"] {
            assert!(!shared_err.to_string().contains(secret), "leaked {secret}: {shared_err}");
        }
        drop(listener);
    }
}
