//! The JSON-RPC server tests exercise the real transport with scripted replies per method.

use std::{
    collections::VecDeque,
    sync::{Arc, Mutex},
    time::Duration,
};

use base_retry::RetryConfig;
use jsonrpsee::{
    RpcModule,
    core::RpcResult,
    server::{Server, ServerHandle},
    types::{ErrorObjectOwned, error::ErrorCode},
};

use crate::{ProverServiceClientBuildError, ProverServiceClientConfig, ProverServiceClientError};

/// Response to a single RPC attempt.
#[derive(Debug, Clone, Copy)]
pub enum ScriptedOutcome {
    /// Temporary outage.
    Retryable,
    /// Invalid request.
    Fatal,
    /// Normal response.
    Success,
}

/// Per-method outcome queue and attempt count.
#[derive(Debug, Default, Clone)]
pub struct Script(Arc<Mutex<(u32, VecDeque<ScriptedOutcome>)>>);

impl Script {
    /// Append responses in call order.
    pub fn queue(&self, outcomes: impl IntoIterator<Item = ScriptedOutcome>) {
        self.0.lock().unwrap().1.extend(outcomes);
    }

    /// Number of attempts so far.
    pub fn calls(&self) -> u32 {
        self.0.lock().unwrap().0
    }

    /// Consume one response, defaulting to success.
    pub fn respond(&self, context: &str) -> RpcResult<()> {
        let mut state = self.0.lock().unwrap();
        state.0 += 1;
        match state.1.pop_front().unwrap_or(ScriptedOutcome::Success) {
            ScriptedOutcome::Success => Ok(()),
            ScriptedOutcome::Retryable => Err(ErrorObjectOwned::owned(
                ProverServiceClientError::ERROR_UNAVAILABLE,
                format!("{context} is temporarily unavailable"),
                None::<()>,
            )),
            ScriptedOutcome::Fatal => Err(ErrorObjectOwned::owned(
                ErrorCode::InvalidParams.code(),
                format!("{context} is invalid"),
                None::<()>,
            )),
        }
    }
}

/// Loopback server paired with a real HTTP client.
#[derive(Debug)]
pub struct RunningServer<C> {
    /// Client for the bound endpoint.
    pub client: C,
    handle: ServerHandle,
}

impl<C> RunningServer<C> {
    /// Bind an ephemeral port and connect the client.
    pub async fn spawn<A: Send + Sync + 'static>(
        api: RpcModule<A>,
        connect: fn(&ProverServiceClientConfig) -> Result<C, ProverServiceClientBuildError>,
        retry: RetryConfig,
    ) -> Self {
        let server = Server::builder().build("127.0.0.1:0").await.unwrap();
        let endpoint = format!("http://{}", server.local_addr().unwrap());
        let handle = server.start(api);
        let client =
            connect(&ProverServiceClientConfig::new(endpoint).with_retry_config(retry)).unwrap();
        Self { client, handle }
    }

    /// Stop accepting connections and wait for shutdown.
    pub async fn shutdown(self) {
        self.handle.stop().unwrap();
        self.handle.stopped().await;
    }
}

impl Script {
    /// Bounded retries with millisecond delays.
    pub fn fast_retry_config() -> RetryConfig {
        RetryConfig::new(3, Duration::from_millis(1), Duration::from_millis(1))
    }
}
