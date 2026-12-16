//! Rollup RPC client implementation for Base rollup nodes.

use alloy_eips::BlockNumberOrTag;
use alloy_provider::RootProvider;
use async_trait::async_trait;
use backon::Retryable;
use base_optimism_rpc::{OptimismRollupProviderExt, OutputAtBlock, SyncStatus};
use base_retry::RetryConfig;
use tracing::debug;

use super::{
    HttpProvider, RpcClientConfig,
    cache::MeteredCache,
    error::{RpcError, RpcResult},
    traits::RollupProvider,
};

/// Rollup RPC client implementation using Alloy.
pub struct RollupClient {
    /// The underlying HTTP provider.
    provider: HttpProvider,
    /// Cache for `optimism_outputAtBlock` responses keyed by L2 block number.
    output_cache: MeteredCache<u64, OutputAtBlock>,
    /// Retry configuration.
    retry_config: RetryConfig,
}

impl std::fmt::Debug for RollupClient {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RollupClient")
            .field("output_cache_entries", &self.output_cache.entry_count())
            .finish_non_exhaustive()
    }
}

impl RollupClient {
    /// Creates a new rollup client from the given configuration.
    pub fn new(config: RpcClientConfig) -> RpcResult<Self> {
        let provider = RootProvider::new(config.build_client()?);

        let mut output_cache =
            MeteredCache::with_capacity("rollup_output_at_block", config.cache_size);
        if let Some(prefix) = &config.metrics_prefix {
            output_cache = output_cache.with_metrics_prefix(prefix);
        }

        Ok(Self { provider, output_cache, retry_config: config.retry_config })
    }

    /// Returns the output-at-block cache.
    pub const fn output_cache(&self) -> &MeteredCache<u64, OutputAtBlock> {
        &self.output_cache
    }

    async fn request_output_at_block(&self, block_number: u64) -> RpcResult<OutputAtBlock> {
        (|| async {
            self.provider
                .optimism_output_at_block(BlockNumberOrTag::Number(block_number))
                .await
                .map_err(|e| {
                    RpcError::InvalidResponse(format!("Failed to get output at block: {e}"))
                })
        })
        .retry(self.retry_config.to_backoff_builder())
        .when(RpcError::is_retryable)
        .notify(|error, delay| {
            debug!(
                error = %error,
                delay = ?delay,
                operation = "RollupClient::output_at_block",
                "retrying RPC read"
            );
        })
        .await
    }
}

#[async_trait]
impl RollupProvider for RollupClient {
    async fn sync_status(&self) -> RpcResult<SyncStatus> {
        (|| async {
            self.provider
                .optimism_sync_status()
                .await
                .map_err(|e| RpcError::InvalidResponse(format!("Failed to get sync status: {e}")))
        })
        .retry(self.retry_config.to_backoff_builder())
        .when(RpcError::is_retryable)
        .notify(|error, delay| {
            debug!(
                error = %error,
                delay = ?delay,
                operation = "RollupClient::sync_status",
                "retrying RPC read"
            );
        })
        .await
    }

    async fn output_at_block(&self, block_number: u64) -> RpcResult<OutputAtBlock> {
        if let Some(cached) = self.output_cache.get(&block_number).await {
            return Ok(cached);
        }

        let output = self.request_output_at_block(block_number).await?;
        self.output_cache.insert(block_number, output).await;

        Ok(output)
    }

    async fn fresh_output_at_block(&self, block_number: u64) -> RpcResult<OutputAtBlock> {
        let output = self.request_output_at_block(block_number).await?;
        self.output_cache.insert(block_number, output).await;

        Ok(output)
    }
}
