//! Standalone health-check HTTP server.
//!
//! Provides:
//! - `GET /healthz` — liveness probe (always 200 while the process is alive)
//! - `GET /readyz`  — readiness probe (200 when the service is fully initialised)
//!
//! This is a lightweight axum-based server intended for services that need
//! standard Kubernetes-style health probes without a full JSON-RPC stack.

use std::{
    net::SocketAddr,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
};

use axum::{Router, extract::State, http::StatusCode, routing::get};
use tokio::net::TcpListener;
use tokio_util::sync::CancellationToken;
use tracing::info;

// ---------------------------------------------------------------------------
// Public API
// ---------------------------------------------------------------------------

/// Health-check HTTP server.
///
/// Exposes `GET /healthz` (liveness) and `GET /readyz` (readiness) endpoints
/// on a dedicated HTTP port.
#[derive(Debug)]
pub struct HealthServer;

impl HealthServer {
    /// Returns an [`axum::Router`] with `/healthz` and `/readyz` routes.
    ///
    /// Use this when you need a custom listener setup or want to compose
    /// health routes with other middleware. For the common case of a
    /// standalone health server, prefer [`serve`](Self::serve) instead.
    pub fn router(ready: Arc<AtomicBool>) -> Router {
        Router::new()
            .route("/healthz", get(|| async { StatusCode::OK }))
            .route(
                "/readyz",
                get(|State(ready): State<Arc<AtomicBool>>| async move {
                    if ready.load(Ordering::Relaxed) {
                        StatusCode::OK
                    } else {
                        StatusCode::SERVICE_UNAVAILABLE
                    }
                }),
            )
            .with_state(ready)
    }

    /// Binds a TCP listener for the health HTTP server.
    ///
    /// Call this before spawning [`serve_listener`](Self::serve_listener) so bind failures
    /// (such as a port already in use) fail startup immediately.
    ///
    /// # Errors
    ///
    /// Returns an error if the TCP listener cannot bind to `addr`.
    pub async fn bind(addr: SocketAddr) -> eyre::Result<TcpListener> {
        Ok(TcpListener::bind(addr).await?)
    }

    /// Serves the health HTTP endpoints on an already-bound [`TcpListener`].
    ///
    /// The server runs until the cancellation token is fired.
    ///
    /// # Arguments
    ///
    /// * `listener` — bound TCP listener to accept connections from
    /// * `ready`    — shared flag; `/readyz` returns 200 when this is `true`
    /// * `cancel`   — token that triggers graceful shutdown
    ///
    /// # Errors
    ///
    /// Returns an error if the server encounters an I/O error while serving.
    pub async fn serve_listener(
        listener: TcpListener,
        ready: Arc<AtomicBool>,
        cancel: CancellationToken,
    ) -> eyre::Result<()> {
        let app = Self::router(ready);
        let addr = listener.local_addr()?;
        info!(%addr, "Health server started");

        axum::serve(listener, app)
            .with_graceful_shutdown(async move { cancel.cancelled().await })
            .await?;

        info!("Health server stopped");
        Ok(())
    }

    /// Starts the health HTTP server.
    ///
    /// The server binds to `addr` and runs until the cancellation token is
    /// fired.
    ///
    /// # Arguments
    ///
    /// * `addr`   — socket address to listen on (e.g. `0.0.0.0:8080`)
    /// * `ready`  — shared flag; `/readyz` returns 200 when this is `true`
    /// * `cancel` — token that triggers graceful shutdown
    ///
    /// # Errors
    ///
    /// Returns an error if the TCP listener cannot bind to `addr`.
    pub async fn serve(
        addr: SocketAddr,
        ready: Arc<AtomicBool>,
        cancel: CancellationToken,
    ) -> eyre::Result<()> {
        let listener = Self::bind(addr).await?;
        Self::serve_listener(listener, ready, cancel).await
    }
}

#[cfg(test)]
mod tests {
    use std::{
        net::SocketAddr,
        sync::{
            Arc,
            atomic::{AtomicBool, Ordering},
        },
    };

    use tokio_util::sync::CancellationToken;

    use super::*;

    /// Starts the health server on an ephemeral port and returns its address
    /// along with a cancellation token for graceful shutdown.
    async fn start_test_server(ready: Arc<AtomicBool>) -> (SocketAddr, CancellationToken) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();

        let app = HealthServer::router(ready);
        let cancel = CancellationToken::new();
        let cancel_for_shutdown = cancel.clone();

        tokio::spawn(async move {
            axum::serve(listener, app)
                .with_graceful_shutdown(async move { cancel_for_shutdown.cancelled().await })
                .await
                .unwrap();
        });

        (addr, cancel)
    }

    #[tokio::test]
    async fn test_liveness_ok_when_not_ready() {
        let ready = Arc::new(AtomicBool::new(false));
        let (addr, cancel) = start_test_server(ready).await;

        let resp = reqwest::get(format!("http://{addr}/healthz")).await.unwrap();
        assert_eq!(resp.status(), 200);

        cancel.cancel();
    }

    #[tokio::test]
    async fn test_readiness_transitions() {
        let ready = Arc::new(AtomicBool::new(false));
        let (addr, cancel) = start_test_server(Arc::clone(&ready)).await;

        // Initially not ready
        let resp = reqwest::get(format!("http://{addr}/readyz")).await.unwrap();
        assert_eq!(resp.status(), 503);

        // Mark as ready
        ready.store(true, Ordering::SeqCst);

        let resp = reqwest::get(format!("http://{addr}/readyz")).await.unwrap();
        assert_eq!(resp.status(), 200);

        // Mark as not ready (shutdown)
        ready.store(false, Ordering::SeqCst);

        let resp = reqwest::get(format!("http://{addr}/readyz")).await.unwrap();
        assert_eq!(resp.status(), 503);

        cancel.cancel();
    }

    #[tokio::test]
    async fn test_bind_and_serve_listener() {
        let listener = HealthServer::bind("127.0.0.1:0".parse().unwrap()).await.unwrap();
        let addr = listener.local_addr().unwrap();
        let ready = Arc::new(AtomicBool::new(true));
        let cancel = CancellationToken::new();
        let handle = tokio::spawn(HealthServer::serve_listener(listener, ready, cancel.clone()));

        let resp = reqwest::get(format!("http://{addr}/readyz")).await.unwrap();
        assert_eq!(resp.status(), 200);

        cancel.cancel();
        handle.await.unwrap().unwrap();
    }

    #[tokio::test]
    async fn test_bind_fails_when_port_in_use() {
        let listener = HealthServer::bind("127.0.0.1:0".parse().unwrap()).await.unwrap();
        let addr = listener.local_addr().unwrap();

        assert!(HealthServer::bind(addr).await.is_err());
    }
}
