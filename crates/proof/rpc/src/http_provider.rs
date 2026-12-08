//! Shared HTTP provider builder with timeout and TLS configuration.

use std::time::Duration;

use alloy_network::Network;
use alloy_provider::RootProvider;
use alloy_rpc_client::RpcClient;
use alloy_transport_http::{Http, reqwest::Client};
use url::Url;

use crate::{RpcError, RpcResult};

/// Builds timeout- and TLS-configured Alloy [`RootProvider`] instances without fillers.
#[derive(Debug, Clone)]
pub struct HttpProviderBuilder {
    /// RPC endpoint URL.
    pub endpoint: Url,
    /// HTTP request timeout.
    pub timeout: Duration,
    /// Skip TLS certificate verification.
    pub skip_tls_verify: bool,
}

impl HttpProviderBuilder {
    /// Default HTTP request timeout.
    pub const DEFAULT_TIMEOUT: Duration = Duration::from_secs(30);

    /// Creates a new builder for `endpoint` with [`Self::DEFAULT_TIMEOUT`] and
    /// TLS verification enabled.
    pub const fn new(endpoint: Url) -> Self {
        Self { endpoint, timeout: Self::DEFAULT_TIMEOUT, skip_tls_verify: false }
    }

    /// Sets the HTTP request timeout.
    pub const fn with_timeout(mut self, timeout: Duration) -> Self {
        self.timeout = timeout;
        self
    }

    /// Sets whether to skip TLS certificate verification.
    pub const fn with_skip_tls_verify(mut self, skip: bool) -> Self {
        self.skip_tls_verify = skip;
        self
    }

    /// Builds a [`RootProvider<N>`] configured with this builder's timeout and TLS settings.
    pub fn build<N: Network>(self) -> RpcResult<RootProvider<N>> {
        let mut builder = Client::builder().timeout(self.timeout);

        if self.skip_tls_verify {
            tracing::warn!("TLS certificate verification is disabled for RPC connection");
            builder = builder.danger_accept_invalid_certs(true);
        }

        let client = builder
            .build()
            .map_err(|e| RpcError::Connection(format!("Failed to build HTTP client: {e}")))?;

        let http = Http::with_client(client, self.endpoint);
        let rpc_client = RpcClient::new(http, false);
        Ok(RootProvider::new(rpc_client))
    }
}

#[cfg(test)]
mod tests {
    use std::{net::TcpListener, sync::mpsc, thread, time::Duration};

    use alloy_network::Ethereum;
    use alloy_provider::Provider;
    use url::Url;

    use super::*;

    #[tokio::test]
    async fn http_provider_builder_enforces_configured_timeout() {
        let listener = TcpListener::bind("127.0.0.1:0").expect("should bind local test listener");
        let addr = listener.local_addr().expect("listener should have local addr");
        let (done_tx, done_rx) = mpsc::channel::<()>();

        let accept_thread = thread::spawn(move || {
            if let Ok((_stream, _)) = listener.accept() {
                let _ = done_rx.recv();
            }
        });

        let endpoint = Url::parse(&format!("http://{addr}")).expect("valid test url");
        let provider = HttpProviderBuilder::new(endpoint)
            .with_timeout(Duration::from_millis(100))
            .build::<Ethereum>()
            .expect("should build provider");

        let result = tokio::time::timeout(Duration::from_secs(5), provider.get_chain_id())
            .await
            .expect("provider request must fail on its configured HTTP timeout, not hang");
        assert!(result.is_err(), "hung TCP server must produce a timeout error");

        let _ = done_tx.send(());
        let _ = accept_thread.join();
    }
}
