//! L1 RPC client implementation.

use std::time::Duration;

use alloy_eips::BlockNumberOrTag;
use alloy_primitives::{Address, B256, Bytes, U256};
use alloy_provider::{Provider, RootProvider};
use alloy_rpc_client::RpcClient;
use alloy_rpc_types_eth::{
    BlockId, Header, TransactionInput, TransactionReceipt, TransactionRequest,
};
use alloy_transport_http::{Http, reqwest::Client};
use async_trait::async_trait;
use backon::Retryable;
use base_retry::RetryConfig;
use url::Url;

use super::{
    HttpProvider,
    cache::MeteredCache,
    config::DEFAULT_CACHE_SIZE,
    error::{RpcError, RpcResult},
    traits::L1Provider,
};

/// Configuration for the L1 client.
#[derive(Debug, Clone)]
pub struct L1ClientConfig {
    /// RPC endpoint URL.
    pub endpoint: Url,
    /// Request timeout.
    pub timeout: Duration,
    /// Cache size for headers and receipts.
    pub cache_size: usize,
    /// Retry configuration.
    pub retry_config: RetryConfig,
    /// Skip TLS certificate verification.
    pub skip_tls_verify: bool,
    /// Optional Prometheus metrics prefix for cache counters.
    pub metrics_prefix: Option<String>,
}

impl L1ClientConfig {
    /// Creates a new L1 client configuration with defaults.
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
}

/// L1 RPC client implementation using Alloy.
pub struct L1Client {
    /// The underlying HTTP provider.
    provider: HttpProvider,
    /// Cache for headers by hash.
    headers_cache: MeteredCache<B256, Header>,
    /// Cache for receipts by block hash.
    receipts_cache: MeteredCache<B256, Vec<TransactionReceipt>>,
    /// Retry configuration.
    retry_config: RetryConfig,
}

impl std::fmt::Debug for L1Client {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("L1Client")
            .field("headers_cache_entries", &self.headers_cache.entry_count())
            .field("receipts_cache_entries", &self.receipts_cache.entry_count())
            .finish_non_exhaustive()
    }
}

impl L1Client {
    /// Creates a new L1 client from the given configuration.
    pub fn new(config: L1ClientConfig) -> RpcResult<Self> {
        // Create reqwest Client with timeout
        let mut builder = Client::builder().timeout(config.timeout);

        if config.skip_tls_verify {
            tracing::warn!("TLS certificate verification is disabled for L1 RPC connection");
            builder = builder.danger_accept_invalid_certs(true);
        }

        let client = builder
            .build()
            .map_err(|e| RpcError::Connection(format!("Failed to build HTTP client: {e}")))?;

        // Create HTTP transport with custom client
        let http = Http::with_client(client, config.endpoint);
        let rpc_client = RpcClient::new(http, false);

        // Create provider directly without fillers (read-only operations)
        let provider = RootProvider::new(rpc_client);

        let mut headers_cache = MeteredCache::with_capacity("l1_headers", config.cache_size);
        let mut receipts_cache = MeteredCache::with_capacity("l1_receipts", config.cache_size);
        if let Some(prefix) = &config.metrics_prefix {
            headers_cache = headers_cache.with_metrics_prefix(prefix);
            receipts_cache = receipts_cache.with_metrics_prefix(prefix);
        }

        Ok(Self { provider, headers_cache, receipts_cache, retry_config: config.retry_config })
    }

    /// Returns the headers cache.
    pub const fn headers_cache(&self) -> &MeteredCache<B256, Header> {
        &self.headers_cache
    }

    /// Returns the receipts cache.
    pub const fn receipts_cache(&self) -> &MeteredCache<B256, Vec<TransactionReceipt>> {
        &self.receipts_cache
    }

    /// Returns the underlying HTTP provider configured with the client's timeout and TLS settings.
    pub const fn provider(&self) -> &HttpProvider {
        &self.provider
    }
}

#[async_trait]
impl L1Provider for L1Client {
    async fn block_number(&self) -> RpcResult<u64> {
        let backoff = self.retry_config.to_backoff_builder();

        (|| async { self.provider.get_block_number().await.map_err(RpcError::from) })
            .retry(backoff)
            .when(|e| e.is_retryable())
            .notify(|err, dur| {
                tracing::debug!(error = %err, delay = ?dur, "Retrying L1Client::block_number");
            })
            .await
    }

    async fn header_by_number(&self, block: BlockNumberOrTag) -> RpcResult<Header> {
        let block_id: BlockId = block.into();

        let backoff = self.retry_config.to_backoff_builder();

        let block = (|| async { self.provider.get_block(block_id).await.map_err(RpcError::from) })
            .retry(backoff)
            .when(|e| e.is_retryable())
            .notify(|err, dur| {
                tracing::debug!(error = %err, delay = ?dur, "Retrying L1Client::header_by_number");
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

        let backoff = self.retry_config.to_backoff_builder();

        let block = (|| async {
            self.provider.get_block(BlockId::Hash(hash.into())).await.map_err(RpcError::from)
        })
        .retry(backoff)
        .when(|e| e.is_retryable())
        .notify(|err, dur| {
            tracing::debug!(error = %err, delay = ?dur, "Retrying L1Client::header_by_hash");
        })
        .await?
        .ok_or_else(|| RpcError::HeaderNotFound(format!("Header not found for hash {hash}")))?;

        let header = block.header;

        // Cache the result
        self.headers_cache.insert(hash, header.clone()).await;

        Ok(header)
    }

    async fn block_receipts(&self, hash: B256) -> RpcResult<Vec<TransactionReceipt>> {
        // Check cache first
        if let Some(receipts) = self.receipts_cache.get(&hash).await {
            return Ok(receipts);
        }

        let backoff = self.retry_config.to_backoff_builder();

        let receipts = (|| async {
            self.provider
                .get_block_receipts(BlockId::Hash(hash.into()))
                .await
                .map_err(RpcError::from)
        })
        .retry(backoff)
        .when(|e| e.is_retryable())
        .notify(|err, dur| {
            tracing::debug!(error = %err, delay = ?dur, "Retrying L1Client::block_receipts");
        })
        .await?
        .ok_or_else(|| {
            RpcError::BlockNotFound(format!("Block receipts not found for hash {hash}"))
        })?;

        // Cache the result
        self.receipts_cache.insert(hash, receipts.clone()).await;

        Ok(receipts)
    }

    async fn code_at(&self, address: Address, block: BlockNumberOrTag) -> RpcResult<Bytes> {
        let block_id = BlockId::Number(block);

        let backoff = self.retry_config.to_backoff_builder();

        (|| async {
            self.provider.get_code_at(address).block_id(block_id).await.map_err(RpcError::from)
        })
        .retry(backoff)
        .when(|e| e.is_retryable())
        .notify(|err, dur| {
            tracing::debug!(error = %err, delay = ?dur, "Retrying L1Client::code_at");
        })
        .await
    }

    async fn call_contract(
        &self,
        to: Address,
        data: Bytes,
        block: BlockNumberOrTag,
    ) -> RpcResult<Bytes> {
        let block_id = BlockId::Number(block);

        let backoff = self.retry_config.to_backoff_builder();

        (|| async {
            let req =
                TransactionRequest::default().to(to).input(TransactionInput::new(data.clone()));
            self.provider.call(req).block(block_id).await.map_err(RpcError::from)
        })
        .retry(backoff)
        .when(|e| e.is_retryable())
        .notify(|err, dur| {
            tracing::debug!(error = %err, delay = ?dur, "Retrying L1Client::call_contract");
        })
        .await
    }

    async fn get_balance(&self, address: Address) -> RpcResult<U256> {
        let backoff = self.retry_config.to_backoff_builder();

        (|| async { self.provider.get_balance(address).await.map_err(RpcError::from) })
            .retry(backoff)
            .when(|e| e.is_retryable())
            .notify(|err, dur| {
                tracing::debug!(error = %err, delay = ?dur, "Retrying L1Client::get_balance");
            })
            .await
    }
}

#[cfg(test)]
mod tests {
    use std::{error::Error as StdError, time::Duration};

    use alloy_provider::Provider;
    use alloy_transport_http::reqwest;
    use tokio::{io::AsyncReadExt, net::TcpListener, sync::oneshot};
    use url::Url;

    use super::{L1Client, L1ClientConfig};

    const TEST_RPC_TIMEOUT: Duration = Duration::from_millis(150);
    const TEST_OUTER_TIMEOUT: Duration = Duration::from_secs(5);

    #[tokio::test]
    async fn provider_enforces_configured_timeout() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let (received_tx, received_rx) = oneshot::channel();

        let server = tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut buf = [0u8; 256];
            let n = socket.read(&mut buf).await.unwrap();
            let _ = received_tx.send(n > 0);
            std::future::pending::<()>().await;
        });

        let url = Url::parse(&format!("http://{addr}")).unwrap();
        let client =
            L1Client::new(L1ClientConfig::new(url).with_timeout(TEST_RPC_TIMEOUT)).unwrap();

        let err = tokio::time::timeout(TEST_OUTER_TIMEOUT, client.provider().get_chain_id())
            .await
            .expect("L1Client::provider should time out within configured timeout")
            .expect_err("expected timeout error from stalling server");

        let received = tokio::time::timeout(TEST_OUTER_TIMEOUT, received_rx)
            .await
            .expect("server should have observed request")
            .expect("server task should not drop channel before receiving bytes");
        assert!(received, "stalling server should have received HTTP request bytes");

        let is_timeout = std::iter::successors(Some(&err as &(dyn StdError + 'static)), |cause| {
            (*cause).source()
        })
        .any(|cause| {
            cause.downcast_ref::<reqwest::Error>().is_some_and(reqwest::Error::is_timeout)
        });
        assert!(is_timeout, "expected reqwest timeout cause in error chain, got: {err:#}");

        server.abort();
    }
}
