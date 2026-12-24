//! L1 RPC client implementation.

use std::time::Duration;

use alloy_eips::BlockNumberOrTag;
use alloy_primitives::{Address, B256, U256};
use alloy_provider::{Provider, RootProvider};
use alloy_rpc_types_eth::{BlockId, Header};
use async_trait::async_trait;
use url::Url;

use super::{
    HttpProvider, RpcClientConfig, RpcClientKind,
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
        let provider = RootProvider::new(config.build_retrying_client(RpcClientKind::L1)?);

        let mut headers_cache = MeteredCache::with_capacity("l1_headers", config.cache_size);
        if let Some(prefix) = &config.metrics_prefix {
            headers_cache = headers_cache.with_metrics_prefix(prefix);
        }

        Ok(Self { provider, headers_cache })
    }

    /// Returns the underlying retrying [`HttpProvider`].
    ///
    /// Intended for read-only RPC and contract calls; use [`Self::build_provider`] for transaction
    /// submission providers.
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

        let block =
            self.provider.get_block(block_id).await.map_err(RpcError::from)?.ok_or_else(|| {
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

        let block = self
            .provider
            .get_block(BlockId::Hash(hash.into()))
            .await
            .map_err(RpcError::from)?
            .ok_or_else(|| RpcError::HeaderNotFound(format!("Header not found for hash {hash}")))?;

        let header = block.header;

        // Cache the result
        self.headers_cache.insert(hash, header.clone()).await;

        Ok(header)
    }

    async fn get_balance(&self, address: Address) -> RpcResult<U256> {
        self.provider.get_balance(address).await.map_err(RpcError::from)
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::Ordering;

    use base_retry::RetryConfig;
    use tokio::net::TcpListener;

    use super::*;
    use crate::test_utils::{http_response, json_rpc_result_body, spawn_http_sequence};

    #[tokio::test(start_paused = true)]
    async fn build_provider_enforces_configured_timeout() {
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind loopback listener");
        let addr = listener.local_addr().expect("local addr");
        let endpoint = Url::parse(&format!("http://user:pass@{addr}/v2/secret-key?token=abc"))
            .expect("valid url");

        let timeout = Duration::from_secs(1);
        let provider =
            L1Client::build_provider(endpoint.clone(), timeout, false).expect("build provider");
        let l1_client =
            L1Client::new(RpcClientConfig::new(endpoint).with_timeout(timeout).with_retry_config(
                RetryConfig::new(0, Duration::from_millis(1), Duration::from_millis(1)),
            ))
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

    #[tokio::test]
    async fn build_provider_does_not_retry_while_l1_client_retries_transient_errors() {
        let (addr, calls, server) = spawn_http_sequence(vec![
            Box::new(|_| http_response("503 Service Unavailable", "", "")),
            Box::new(|_| http_response("503 Service Unavailable", "", "")),
            Box::new(|body| {
                let ok = json_rpc_result_body(&body, "0x1");
                http_response("200 OK", "content-type: application/json\r\n", &ok)
            }),
        ])
        .await;

        let endpoint = Url::parse(&format!("http://{addr}")).expect("valid url");
        let raw_provider =
            L1Client::build_provider(endpoint.clone(), Duration::from_secs(2), false)
                .expect("build raw provider");
        let _ = raw_provider.get_chain_id().await.expect_err("raw provider must not retry 503");
        assert_eq!(calls.load(Ordering::SeqCst), 1);

        let l1_client = L1Client::new(
            RpcClientConfig::new(endpoint).with_timeout(Duration::from_secs(2)).with_retry_config(
                RetryConfig::new(1, Duration::from_millis(1), Duration::from_millis(5)),
            ),
        )
        .expect("build l1 client");
        let chain_id =
            l1_client.provider().get_chain_id().await.expect("l1 client provider should retry 503");
        assert_eq!(chain_id, 1);
        assert_eq!(calls.load(Ordering::SeqCst), 3);
        server.await.expect("server task");
    }
}
