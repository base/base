//! Retry only explicitly idempotent operations. Claims, heartbeats and abandons run once.

use backon::Retryable;
use base_retry::RetryConfig;
use jsonrpsee::core::client::Error;

use crate::ProverServiceClientError;

/// Retry a transient prover-service error using the configured backoff and log each retry.
pub async fn retry<T, F: Future<Output = Result<T, Error>>>(
    config: RetryConfig,
    call: impl Fn() -> F,
    notify: impl Fn(&ProverServiceClientError, std::time::Duration),
) -> Result<T, ProverServiceClientError> {
    (|| async { call().await.map_err(ProverServiceClientError::from) })
        .retry(config.to_backoff_builder())
        .when(ProverServiceClientError::is_retryable)
        .notify(notify)
        .await
}
