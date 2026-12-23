//! L1 RPC client implementation.

use std::time::Duration;

use alloy_eips::BlockNumberOrTag;
use alloy_primitives::{Address, B256, U256};
use alloy_provider::{Provider, RootProvider};
use alloy_rpc_types_eth::{BlockId, Header};
use async_trait::async_trait;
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
        let provider = RootProvider::new(config.build_retrying_client()?);

        let mut headers_cache = MeteredCache::with_capacity("l1_headers", config.cache_size);
        if let Some(prefix) = &config.metrics_prefix {
            headers_cache = headers_cache.with_metrics_prefix(prefix);
        }

        Ok(Self { provider, headers_cache })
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
    use std::sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    };

    use base_retry::RetryConfig;
    use tokio::{
        io::{AsyncReadExt, AsyncWriteExt},
        net::{TcpListener, TcpStream},
    };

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

    #[tokio::test]
    async fn build_provider_does_not_retry_while_l1_client_retries_transient_errors() {
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind loopback");
        let addr = listener.local_addr().expect("local addr");
        let calls = Arc::new(AtomicUsize::new(0));
        let server_calls = Arc::clone(&calls);

        let server = tokio::spawn(async move {
            // Expect 1 call from build_provider (503, no retry) + 2 calls from L1Client (503 -> 200).
            for attempt in 0..3 {
                let (mut stream, _) = listener.accept().await.expect("accept");
                server_calls.fetch_add(1, Ordering::SeqCst);
                let body = read_http_request_body(&mut stream).await;
                let response = if attempt < 2 {
                    "HTTP/1.1 503 Service Unavailable\r\ncontent-length: 0\r\nconnection: close\r\n\r\n"
                        .to_string()
                } else {
                    let json: serde_json::Value = serde_json::from_slice(&body).expect("json");
                    let body = format!(r#"{{"jsonrpc":"2.0","id":{},"result":"0x1"}}"#, json["id"]);
                    format!(
                        "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                        body.len()
                    )
                };
                stream.write_all(response.as_bytes()).await.expect("write response");
                let _ = stream.shutdown().await;
            }
        });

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
