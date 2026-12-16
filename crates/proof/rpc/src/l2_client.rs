//! L2 RPC client implementation.

use alloy_eips::BlockNumberOrTag;
use alloy_primitives::{Address, B256};
use alloy_provider::{Provider, RootProvider};
use alloy_rpc_types_eth::{BlockId, EIP1186AccountProofResponse};
use async_trait::async_trait;
use backon::Retryable;
use base_retry::RetryConfig;
use tracing::debug;

use super::{
    L2HttpProvider, RpcClientConfig,
    cache::MeteredCache,
    error::{RpcError, RpcResult},
    traits::L2Provider,
    types::BaseHeader,
};

/// Cache key for account proofs (address + block hash).
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct ProofCacheKey {
    /// Account address.
    pub address: Address,
    /// Block hash.
    pub block_hash: B256,
}

impl ProofCacheKey {
    /// Creates a new proof cache key.
    pub const fn new(address: Address, block_hash: B256) -> Self {
        Self { address, block_hash }
    }
}

/// L2 RPC client implementation using Alloy.
pub struct L2Client {
    /// The underlying HTTP provider (Base network for deposit tx support).
    provider: L2HttpProvider,
    /// Cache for headers by hash.
    headers_cache: MeteredCache<B256, BaseHeader>,
    /// Cache for account proofs.
    proofs_cache: MeteredCache<ProofCacheKey, EIP1186AccountProofResponse>,
    /// Retry configuration.
    retry_config: RetryConfig,
}

impl std::fmt::Debug for L2Client {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("L2Client")
            .field("headers_cache_entries", &self.headers_cache.entry_count())
            .field("proofs_cache_entries", &self.proofs_cache.entry_count())
            .finish_non_exhaustive()
    }
}

impl L2Client {
    /// Creates a new L2 client from the given configuration.
    pub fn new(config: RpcClientConfig) -> RpcResult<Self> {
        let provider = RootProvider::new(config.build_client()?);
        let mut headers_cache = MeteredCache::with_capacity("l2_headers", config.cache_size);
        let mut proofs_cache = MeteredCache::with_capacity("l2_proofs", config.cache_size);
        if let Some(prefix) = &config.metrics_prefix {
            headers_cache = headers_cache.with_metrics_prefix(prefix);
            proofs_cache = proofs_cache.with_metrics_prefix(prefix);
        }

        Ok(Self { provider, headers_cache, proofs_cache, retry_config: config.retry_config })
    }

    /// Returns the headers cache.
    pub const fn headers_cache(&self) -> &MeteredCache<B256, BaseHeader> {
        &self.headers_cache
    }

    /// Returns the proofs cache.
    pub const fn proofs_cache(&self) -> &MeteredCache<ProofCacheKey, EIP1186AccountProofResponse> {
        &self.proofs_cache
    }

    /// Returns a reference to the underlying provider.
    pub const fn provider(&self) -> &L2HttpProvider {
        &self.provider
    }

    /// Returns a reference to the retry configuration.
    pub const fn retry_config(&self) -> &RetryConfig {
        &self.retry_config
    }
}

#[async_trait]
impl L2Provider for L2Client {
    async fn get_proof(
        &self,
        address: Address,
        block_hash: B256,
    ) -> RpcResult<EIP1186AccountProofResponse> {
        let cache_key = ProofCacheKey::new(address, block_hash);

        if let Some(proof) = self.proofs_cache.get(&cache_key).await {
            return Ok(proof);
        }

        let empty_keys: Vec<B256> = vec![];
        let proof: EIP1186AccountProofResponse = (|| async {
            self.provider
                .get_proof(address, empty_keys.clone())
                .hash(block_hash)
                .await
                .map_err(RpcError::from)
        })
        .retry(self.retry_config.to_backoff_builder())
        .when(RpcError::is_retryable)
        .notify(|error, delay| {
            debug!(
                error = %error,
                delay = ?delay,
                operation = "L2Client::get_proof",
                "retrying RPC read"
            );
        })
        .await?;

        // Cache the result
        self.proofs_cache.insert(cache_key, proof.clone()).await;

        Ok(proof)
    }

    async fn header_by_number(&self, block: BlockNumberOrTag) -> RpcResult<BaseHeader> {
        let block_id: BlockId = block.into();

        let block = (|| async { self.provider.get_block(block_id).await.map_err(RpcError::from) })
            .retry(self.retry_config.to_backoff_builder())
            .when(RpcError::is_retryable)
            .notify(|error, delay| {
                debug!(
                    error = %error,
                    delay = ?delay,
                    operation = "L2Client::header_by_number",
                    "retrying RPC read"
                );
            })
            .await?
            .ok_or_else(|| {
                RpcError::HeaderNotFound(format!("Header not found for {block_id:?}"))
            })?;

        let header = block.header;

        // Cache by hash
        self.headers_cache.insert(header.hash, header.clone()).await;

        Ok(header)
    }
}
