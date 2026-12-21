//! Internal HTTP liveness (`/healthz`) and readiness (`/readyz`) server.

use std::{
    future::Future,
    pin::Pin,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};

use axum::{
    Router,
    extract::State,
    http::StatusCode,
    response::{IntoResponse, Response},
    routing::get,
};
use base_prover_service_db::DatabaseConfig;
use eyre::eyre;
use sqlx::PgPool;
use tokio::{net::TcpListener, task::JoinHandle};
use tokio_util::sync::CancellationToken;
use tracing::warn;

/// Default timeout for the database readiness probe (`SELECT 1`).
pub(crate) const DEFAULT_DB_HEALTH_TIMEOUT: Duration = Duration::from_secs(2);

/// Database readiness probe abstraction for `/readyz`.
pub(crate) trait DbReadinessProbe: Send + Sync {
    /// Checks whether the backing database is reachable.
    fn check_db(&self) -> Pin<Box<dyn Future<Output = Result<(), String>> + Send + '_>>;
}

/// `PostgreSQL` readiness probe that executes `SELECT 1` with a bounded timeout.
#[derive(Debug, Clone)]
pub(crate) struct PgReadinessProbe {
    pool: PgPool,
    timeout: Duration,
}

impl PgReadinessProbe {
    /// Creates a new `PostgreSQL` readiness probe with the default timeout.
    pub(crate) const fn new(pool: PgPool) -> Self {
        Self { pool, timeout: DEFAULT_DB_HEALTH_TIMEOUT }
    }
}

impl DbReadinessProbe for PgReadinessProbe {
    fn check_db(&self) -> Pin<Box<dyn Future<Output = Result<(), String>> + Send + '_>> {
        Box::pin(async move {
            match tokio::time::timeout(self.timeout, DatabaseConfig::check_health(&self.pool)).await
            {
                Ok(Ok(())) => Ok(()),
                Ok(Err(err)) => Err(err.to_string()),
                Err(_) => Err(format!(
                    "database health check timed out after {}ms",
                    self.timeout.as_millis()
                )),
            }
        })
    }
}

/// Shared readiness state for the internal health server.
pub(crate) struct ReadinessState {
    requester_rpc_bound: AtomicBool,
    worker_rpc_bound: AtomicBool,
    db_probe: Arc<dyn DbReadinessProbe>,
}

impl std::fmt::Debug for ReadinessState {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ReadinessState")
            .field("requester_rpc_bound", &self.requester_rpc_bound.load(Ordering::Acquire))
            .field("worker_rpc_bound", &self.worker_rpc_bound.load(Ordering::Acquire))
            .finish_non_exhaustive()
    }
}

impl ReadinessState {
    /// Creates a new readiness state with both RPC listeners initially unbound.
    pub(crate) fn new(db_probe: Arc<dyn DbReadinessProbe>) -> Arc<Self> {
        Arc::new(Self {
            requester_rpc_bound: AtomicBool::new(false),
            worker_rpc_bound: AtomicBool::new(false),
            db_probe,
        })
    }

    /// Marks the requester RPC listener bound or unbound.
    pub(crate) fn set_requester_rpc_bound(&self, bound: bool) {
        self.requester_rpc_bound.store(bound, Ordering::Release);
    }

    /// Marks the worker RPC listener bound or unbound.
    pub(crate) fn set_worker_rpc_bound(&self, bound: bool) {
        self.worker_rpc_bound.store(bound, Ordering::Release);
    }

    /// Marks the service not ready (e.g., when shutting down).
    pub(crate) fn mark_not_ready(&self) {
        self.requester_rpc_bound.store(false, Ordering::Release);
        self.worker_rpc_bound.store(false, Ordering::Release);
    }

    /// Returns `true` when both RPC listeners are bound and accepting traffic.
    pub(crate) fn listeners_bound(&self) -> bool {
        self.requester_rpc_bound.load(Ordering::Acquire)
            && self.worker_rpc_bound.load(Ordering::Acquire)
    }
}

/// Builds the Axum router serving `/healthz` and `/readyz`.
pub(crate) fn health_router(state: Arc<ReadinessState>) -> Router {
    Router::new()
        .route("/healthz", get(healthz_handler))
        .route("/readyz", get(readyz_handler))
        .with_state(state)
}

/// Spawns the internal health HTTP server on a pre-bound listener.
pub(crate) fn spawn_health_server(
    listener: TcpListener,
    state: Arc<ReadinessState>,
    cancel: CancellationToken,
) -> JoinHandle<eyre::Result<()>> {
    let app = health_router(state);
    tokio::spawn(async move {
        axum::serve(listener, app)
            .with_graceful_shutdown(async move {
                cancel.cancelled().await;
            })
            .await
            .map_err(|e| eyre!("health HTTP server stopped unexpectedly: {e}"))
    })
}

async fn healthz_handler() -> (StatusCode, &'static str) {
    (StatusCode::OK, "ok\n")
}

async fn readyz_handler(State(state): State<Arc<ReadinessState>>) -> Response {
    if !state.listeners_bound() {
        return (StatusCode::SERVICE_UNAVAILABLE, "not ready\n").into_response();
    }

    match state.db_probe.check_db().await {
        Ok(()) => (StatusCode::OK, "ready\n").into_response(),
        Err(err) => {
            warn!(error = %err, "prover service readiness check failed");
            (StatusCode::SERVICE_UNAVAILABLE, "not ready\n").into_response()
        }
    }
}

#[cfg(test)]
mod tests {
    use tokio::{
        io::{AsyncReadExt, AsyncWriteExt},
        net::TcpStream,
    };

    use super::*;

    struct StubDbProbe {
        healthy: AtomicBool,
    }

    impl StubDbProbe {
        fn new(healthy: bool) -> Arc<Self> {
            Arc::new(Self { healthy: AtomicBool::new(healthy) })
        }
    }

    impl DbReadinessProbe for StubDbProbe {
        fn check_db(&self) -> Pin<Box<dyn Future<Output = Result<(), String>> + Send + '_>> {
            let healthy = self.healthy.load(Ordering::Acquire);
            Box::pin(async move {
                if healthy { Ok(()) } else { Err("simulated db failure".to_string()) }
            })
        }
    }

    async fn http_get(addr: std::net::SocketAddr, path: &str) -> String {
        let mut stream = TcpStream::connect(addr).await.expect("connect to health server");
        let request =
            format!("GET {path} HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n");
        stream.write_all(request.as_bytes()).await.expect("write HTTP request");
        let mut response = String::new();
        stream.read_to_string(&mut response).await.expect("read HTTP response");
        response
    }

    #[tokio::test]
    async fn healthz_returns_ok() {
        let (status, body) = healthz_handler().await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body, "ok\n");
    }

    #[tokio::test]
    async fn readyz_requires_both_rpc_listeners_bound() {
        let state = ReadinessState::new(StubDbProbe::new(true));

        assert_eq!(
            readyz_handler(State(Arc::clone(&state))).await.status(),
            StatusCode::SERVICE_UNAVAILABLE
        );

        state.set_requester_rpc_bound(true);
        assert_eq!(
            readyz_handler(State(Arc::clone(&state))).await.status(),
            StatusCode::SERVICE_UNAVAILABLE
        );

        state.set_requester_rpc_bound(false);
        state.set_worker_rpc_bound(true);
        assert_eq!(
            readyz_handler(State(Arc::clone(&state))).await.status(),
            StatusCode::SERVICE_UNAVAILABLE
        );

        state.set_requester_rpc_bound(true);
        assert_eq!(readyz_handler(State(Arc::clone(&state))).await.status(), StatusCode::OK);

        state.mark_not_ready();
        assert_eq!(readyz_handler(State(state)).await.status(), StatusCode::SERVICE_UNAVAILABLE);
    }

    #[tokio::test]
    async fn readyz_returns_503_when_db_unhealthy() {
        let state = ReadinessState::new(StubDbProbe::new(false));
        state.set_requester_rpc_bound(true);
        state.set_worker_rpc_bound(true);

        let response = readyz_handler(State(state)).await;
        assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
    }

    #[tokio::test]
    async fn health_server_serves_endpoints_and_shuts_down_on_cancel() {
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind ephemeral port");
        let addr = listener.local_addr().expect("read local addr");
        let probe = StubDbProbe::new(true);
        let state = ReadinessState::new(probe);
        state.set_requester_rpc_bound(true);
        state.set_worker_rpc_bound(true);

        let cancel = CancellationToken::new();
        let handle = spawn_health_server(listener, Arc::clone(&state), cancel.clone());

        let healthz = http_get(addr, "/healthz").await;
        assert!(healthz.starts_with("HTTP/1.1 200 OK"), "unexpected /healthz response: {healthz}");
        assert!(healthz.ends_with("\r\n\r\nok\n"));

        let readyz = http_get(addr, "/readyz").await;
        assert!(readyz.starts_with("HTTP/1.1 200 OK"), "unexpected /readyz response: {readyz}");
        assert!(readyz.ends_with("\r\n\r\nready\n"));

        state.mark_not_ready();
        let not_ready = http_get(addr, "/readyz").await;
        assert!(
            not_ready.starts_with("HTTP/1.1 503 Service Unavailable"),
            "unexpected /readyz response after mark_not_ready: {not_ready}"
        );

        cancel.cancel();
        handle.await.expect("health task should join").expect("health server should exit cleanly");
    }
}
